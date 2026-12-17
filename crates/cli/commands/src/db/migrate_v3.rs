//! `reth db migrate-v3` command and `--storage.v3` startup auto-migration helper.
//!
//! Streams `HashedAccounts`, `HashedStorages`, `Bytecodes`, and operational metadata from a v2
//! MDBX database into `evmdb` immutable slabs and `evmdb-trie` flat Merkle slabs via
//! [`reth_evmdb::migrate::migrate_v2_to_v3`], leaving `static_files/` and `rocksdb/` untouched and
//! verifying bit-exact tip `state_root` before flipping persisted storage settings to
//! [`StorageSettings::v3()`](reth_db_api::models::StorageSettings::v3).

use crate::common::CliNodeTypes;
use alloy_consensus::BlockHeader;
use alloy_primitives::{BlockNumber, B256};
use clap::Parser;
use reth_chainspec::EthChainSpec;
use reth_db::{mdbx::DatabaseArguments, open_db_read_only};
use reth_db_api::{
    cursor::DbCursorRO, database::Database, table::Value, tables, transaction::DbTx,
};
use reth_ethereum_primitives::EthPrimitives;
use reth_evmdb::{
    migrate::{migrate_v2_to_v3, migrate_v2_to_v3_with_config, MigrationReport},
    EvmdbConfig,
};
use reth_node_core::dirs::{ChainPath, DataDirPath};
use reth_primitives_traits::NodePrimitives;
use reth_provider::{providers::StaticFileProvider, HeaderProvider};
use reth_stages_types::StageId;
use std::path::{Path, PathBuf};
use tracing::info;

/// Filename of the dual-slot CRC32C superblock created inside the `evmdb` directory.
pub const EVMDB_SUPERBLOCK_FILENAME: &str = "evmdb.superblock";

/// `reth db migrate-v3` command for migrating v2 MDBX storage to v3 (`evmdb`).
#[derive(Debug, Parser)]
pub struct Command {
    /// Target directory for `evmdb` slabs. Defaults to `<datadir>/evmdb`.
    #[arg(long, value_name = "PATH")]
    pub evmdb_dir: Option<PathBuf>,

    /// Expected bit-exact tip Ethereum MPT `state_root`.
    ///
    /// If omitted, resolved automatically (read-only) from the tip block header in MDBX or
    /// `static_files/`.
    #[arg(long, value_name = "B256")]
    pub expected_tip_root: Option<B256>,

    /// Remove `db/mdbx.dat` (and `db/mdbx.lck`) after bit-exact tip `state_root` verification
    /// and durable `evmdb` checkpoint succeed.
    ///
    /// Never modifies or deletes `static_files/` or `rocksdb/`.
    #[arg(long, default_value_t = false)]
    pub remove_mdbx: bool,

    /// Disable `O_DIRECT` when writing `evmdb` slabs (useful on filesystems without direct I/O).
    #[arg(long, default_value_t = false)]
    pub no_o_direct: bool,
}

impl Command {
    /// Execute the v2 (MDBX) -> v3 (`evmdb`) storage migration.
    pub async fn execute<N: CliNodeTypes>(
        self,
        data_dir: &ChainPath<DataDirPath>,
        chain: &N::ChainSpec,
        db_args: DatabaseArguments,
    ) -> eyre::Result<()>
    where
        N::Primitives: NodePrimitives<BlockHeader: Value>,
    {
        let evmdb_dir = self.evmdb_dir.unwrap_or_else(|| data_dir.evmdb());
        let expected_tip_root = match self.expected_tip_root {
            Some(root) => root,
            None => {
                let (_tip_block, root) = resolve_expected_tip_root::<N::Primitives>(
                    &data_dir.db(),
                    &data_dir.static_files(),
                    chain.genesis_header().state_root(),
                    db_args,
                )?;
                root
            }
        };

        let report = run_v2_to_v3_migration(
            data_dir.data_dir(),
            &evmdb_dir,
            expected_tip_root,
            self.no_o_direct,
        )?;

        println!("v2 -> v3 (evmdb) migration complete:");
        println!("  evmdb dir:         {}", evmdb_dir.display());
        println!("  tip block:         {}", report.tip_block);
        println!("  tip hash:          {}", report.tip_hash);
        println!("  state root:        {} (verified bit-exact)", report.state_root);
        println!("  hashed accounts:   {}", report.accounts_migrated);
        println!("  hashed storages:   {}", report.storage_slots_migrated);
        println!("  bytecodes:         {}", report.bytecodes_migrated);
        println!("  metadata entries:  {}", report.metadata_entries_migrated);
        println!("  radix bytes:       {}", report.radix_bytes_written);
        println!("  meta L2 bytes:     {}", report.metadata_slab_bytes_written);
        println!("  elapsed:           {:.2?}", report.elapsed);

        if self.remove_mdbx {
            remove_mdbx_files(&data_dir.db())?;
            println!(
                "  removed MDBX:      {} (static_files/ and rocksdb/ untouched)",
                data_dir.db().display()
            );
        }

        Ok(())
    }
}

/// Resolves the tip block number and expected tip header `state_root` strictly read-only from
/// MDBX (`StageCheckpoints` / `CanonicalHeaders` / `Headers`) and, when headers live in static
/// files (v2 layout), from read-only `StaticFileProvider`.
///
/// Never opens `rocksdb/` and never writes to `static_files/` or `db/`.
pub fn resolve_expected_tip_root<N>(
    db_path: &Path,
    static_files_path: &Path,
    genesis_state_root: B256,
    db_args: DatabaseArguments,
) -> eyre::Result<(BlockNumber, B256)>
where
    N: NodePrimitives<BlockHeader: Value>,
{
    let (tip_block, mdbx_header_root) = {
        let mdbx = open_db_read_only(db_path, db_args)?;
        let mut tx = mdbx.tx()?;
        tx.disable_long_read_transaction_safety();

        let tip_block = tx
            .get::<tables::StageCheckpoints>(StageId::Finish.to_string())?
            .map(|cp| cp.block_number)
            .or_else(|| {
                tx.cursor_read::<tables::CanonicalHeaders>()
                    .ok()
                    .and_then(|mut c| c.last().ok().flatten())
                    .map(|(num, _)| num)
            })
            .unwrap_or(0);

        let header_root = tx.get::<tables::Headers>(tip_block)?.map(|h| h.state_root);
        (tip_block, header_root)
    };

    if let Some(root) = mdbx_header_root {
        return Ok((tip_block, root));
    }

    if static_files_path.is_dir() {
        let sf_provider = StaticFileProvider::<N>::read_only(static_files_path)?;
        if let Some(header) = sf_provider.header_by_number(tip_block)? {
            return Ok((tip_block, header.state_root()));
        }
    }

    if tip_block == 0 {
        return Ok((0, genesis_state_root));
    }

    eyre::bail!(
        "could not locate header for tip block {tip_block} in MDBX ({}) or static_files ({});          pass --expected-tip-root explicitly",
        db_path.display(),
        static_files_path.display()
    )
}

/// Runs `migrate_v2_to_v3` (or `migrate_v2_to_v3_with_config` when `no_o_direct` is set), cleaning
/// up a freshly created incomplete `evmdb.superblock` if migration fails (e.g., on state-root
/// mismatch) so subsequent runs can retry cleanly.
fn run_v2_to_v3_migration(
    mdbx_datadir: &Path,
    evmdb_dir: &Path,
    expected_tip_root: B256,
    no_o_direct: bool,
) -> eyre::Result<MigrationReport> {
    let superblock_path = evmdb_dir.join(EVMDB_SUPERBLOCK_FILENAME);
    let had_superblock = superblock_path.exists();

    let res = if no_o_direct {
        let cfg = EvmdbConfig::default().with_o_direct(false);
        migrate_v2_to_v3_with_config(mdbx_datadir, evmdb_dir, expected_tip_root, cfg)
    } else {
        migrate_v2_to_v3(mdbx_datadir, evmdb_dir, expected_tip_root)
    };

    match res {
        Ok(report) => Ok(report),
        Err(err) => {
            if !had_superblock && superblock_path.exists() {
                let _ = std::fs::remove_file(&superblock_path);
            }
            Err(err.into())
        }
    }
}

/// Removes `mdbx.dat` and `mdbx.lck` inside `db_path` after a verified v3 migration.
fn remove_mdbx_files(db_path: &Path) -> eyre::Result<()> {
    for name in ["mdbx.dat", "mdbx.lck"] {
        let path = db_path.join(name);
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Node startup auto-migration helper for `--storage.v3`.
///
/// When `--storage.v3` is enabled and `$datadir/evmdb/evmdb.superblock` does not exist while
/// `$datadir/db/mdbx.dat` exists, automatically streams the v2 MDBX snapshot into
/// `$datadir/evmdb` via [`migrate_v2_to_v3`] while leaving `db/mdbx.dat`, `static_files/`, and
/// `rocksdb/` untouched.
pub fn maybe_auto_migrate_v2_to_v3<C: EthChainSpec>(
    data_dir: &ChainPath<DataDirPath>,
    chain: &C,
    db_args: DatabaseArguments,
) -> eyre::Result<Option<MigrationReport>> {
    let evmdb_dir = data_dir.evmdb();
    let superblock_path = evmdb_dir.join(EVMDB_SUPERBLOCK_FILENAME);
    let mdbx_dat_path = data_dir.db().join("mdbx.dat");

    if superblock_path.exists() || !mdbx_dat_path.exists() {
        return Ok(None);
    }

    info!(
        target: "reth::cli",
        src = %data_dir.db().display(),
        dst = %evmdb_dir.display(),
        "--storage.v3 enabled on v2 MDBX snapshot without evmdb.superblock; running automatic v2 -> v3 migration"
    );

    let (tip_block, expected_tip_root) = resolve_expected_tip_root::<EthPrimitives>(
        &data_dir.db(),
        &data_dir.static_files(),
        chain.genesis_header().state_root(),
        db_args,
    )?;

    let report = run_v2_to_v3_migration(data_dir.data_dir(), &evmdb_dir, expected_tip_root, false)?;

    info!(
        target: "reth::cli",
        tip_block,
        state_root = ?report.state_root,
        accounts_migrated = report.accounts_migrated,
        storage_slots_migrated = report.storage_slots_migrated,
        bytecodes_migrated = report.bytecodes_migrated,
        elapsed = ?report.elapsed,
        "Automatic v2 -> v3 (evmdb) migration complete (db/mdbx.dat, static_files/, and rocksdb/ untouched)"
    );

    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_primitives::{keccak256, Address, Bytes, U256};
    use reth_chainspec::MAINNET;
    use reth_db::init_db;
    use reth_db_api::{models::StorageSettings, transaction::DbTxMut};
    use reth_evmdb::EvmdbEnv;
    use reth_node_core::args::DatadirArgs;
    use reth_primitives_traits::{Account, Bytecode, StorageEntry};
    use reth_stages_types::StageCheckpoint;
    use reth_storage_api::metadata::keys as metadata_keys;
    use reth_trie::test_utils::state_root as reference_state_root;
    use std::collections::BTreeMap;

    fn build_sample_v2_datadir() -> (tempfile::TempDir, ChainPath<DataDirPath>, B256, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let datadir_args = DatadirArgs {
            datadir: reth_node_core::dirs::MaybePlatformPath::from(tmp.path().to_path_buf()),
            ..Default::default()
        };
        let data_dir = datadir_args.resolve_datadir(MAINNET.chain);
        let db_path = data_dir.db();
        let sf_path = data_dir.static_files();
        let rdb_path = data_dir.rocksdb();
        std::fs::create_dir_all(&db_path).unwrap();
        std::fs::create_dir_all(&sf_path).unwrap();
        std::fs::create_dir_all(&rdb_path).unwrap();

        let sf_sentinel = sf_path.join("sentinel.txt");
        let rdb_sentinel = rdb_path.join("sentinel.txt");
        std::fs::write(&sf_sentinel, b"sf-intact").unwrap();
        std::fs::write(&rdb_sentinel, b"rdb-intact").unwrap();

        let mut ref_state: BTreeMap<Address, (Account, BTreeMap<B256, U256>)> = BTreeMap::new();
        let tip_block = 7u64;
        let tip_hash = keccak256(b"tip_7");
        let code = Bytes::from_static(&[0x60, 0x01, 0x60, 0x00, 0xf3]);
        let code_hash = keccak256(&code);

        let v2_db = init_db(&db_path, DatabaseArguments::test()).unwrap();
        {
            let tx = v2_db.tx_mut().unwrap();
            for i in 1u64..=10 {
                let mut addr_bytes = [0u8; 20];
                addr_bytes[12..].copy_from_slice(&i.to_be_bytes());
                let addr = Address::from(addr_bytes);
                let h_addr = keccak256(addr);
                let acc = Account {
                    nonce: i,
                    balance: U256::from(i * 1000),
                    bytecode_hash: (i == 1).then_some(code_hash),
                };
                tx.put::<tables::HashedAccounts>(h_addr, acc).unwrap();

                let mut slots = BTreeMap::new();
                for s in 0u64..3 {
                    let slot = B256::from(U256::from(s + 1).to_be_bytes::<32>());
                    let h_slot = keccak256(slot);
                    let val = U256::from(i * 10 + s + 1);
                    tx.put::<tables::HashedStorages>(h_addr, StorageEntry { key: h_slot, value: val })
                        .unwrap();
                    slots.insert(slot, val);
                }
                ref_state.insert(addr, (acc, slots));
            }
            tx.put::<tables::Bytecodes>(code_hash, Bytecode::new_raw(code)).unwrap();
            tx.put::<tables::StageCheckpoints>(
                StageId::Finish.to_string(),
                StageCheckpoint::new(tip_block),
            )
            .unwrap();
            tx.put::<tables::CanonicalHeaders>(tip_block, tip_hash).unwrap();
            let expected_root = reference_state_root(ref_state);
            let header = Header { number: tip_block, state_root: expected_root, ..Default::default() };
            tx.put::<tables::Headers>(tip_block, header).unwrap();
            tx.put::<tables::Metadata>(
                metadata_keys::STORAGE_SETTINGS.to_owned(),
                serde_json::to_vec(&StorageSettings::v2()).unwrap(),
            )
            .unwrap();
            tx.commit().unwrap();
            return (tmp, data_dir, expected_root, sf_sentinel, rdb_sentinel);
        }
    }

    #[test]
    fn parse_migrate_v3_cli_flags() {
        let cmd = Command::try_parse_from(["migrate-v3"]).unwrap();
        assert!(!cmd.remove_mdbx);
        assert!(!cmd.no_o_direct);
        assert!(cmd.evmdb_dir.is_none());
        assert!(cmd.expected_tip_root.is_none());

        let root = B256::repeat_byte(0x42);
        let root_str = format!("{root:#x}");
        let cmd = Command::try_parse_from([
            "migrate-v3",
            "--remove-mdbx",
            "--no-o-direct",
            "--evmdb-dir",
            "/tmp/custom-evmdb",
            "--expected-tip-root",
            &root_str,
        ])
        .unwrap();
        assert!(cmd.remove_mdbx);
        assert!(cmd.no_o_direct);
        assert_eq!(cmd.evmdb_dir, Some(PathBuf::from("/tmp/custom-evmdb")));
        assert_eq!(cmd.expected_tip_root, Some(root));
    }

    #[test]
    fn auto_migrate_v2_to_v3_preserves_v2_files_and_is_idempotent() {
        let (_tmp, data_dir, expected_root, sf_sentinel, rdb_sentinel) = build_sample_v2_datadir();

        assert!(data_dir.db().join("mdbx.dat").exists());
        assert!(!data_dir.evmdb().join(EVMDB_SUPERBLOCK_FILENAME).exists());

        // First call auto-migrates into $datadir/evmdb leaving db/mdbx.dat, static_files/, rocksdb/ untouched.
        let report = maybe_auto_migrate_v2_to_v3(&data_dir, MAINNET.as_ref(), DatabaseArguments::test())
            .unwrap()
            .expect("should trigger auto-migration");
        assert_eq!(report.accounts_migrated, 10);
        assert_eq!(report.storage_slots_migrated, 30);
        assert_eq!(report.bytecodes_migrated, 1);
        assert_eq!(report.state_root, expected_root);

        assert!(data_dir.evmdb().join(EVMDB_SUPERBLOCK_FILENAME).exists());
        assert!(data_dir.db().join("mdbx.dat").exists());
        assert_eq!(std::fs::read(&sf_sentinel).unwrap(), b"sf-intact");
        assert_eq!(std::fs::read(&rdb_sentinel).unwrap(), b"rdb-intact");

        // Reopen migrated evmdb and verify StorageSettings::v3().
        let env = EvmdbEnv::open(data_dir.evmdb(), EvmdbConfig::for_testing()).unwrap();
        assert_eq!(env.storage_settings(), StorageSettings::v3());
        drop(env);

        // Second call sees evmdb/evmdb.superblock and becomes a no-op.
        let second =
            maybe_auto_migrate_v2_to_v3(&data_dir, MAINNET.as_ref(), DatabaseArguments::test())
                .unwrap();
        assert!(second.is_none());
    }

    #[test]
    fn remove_mdbx_only_deletes_mdbx_files() {
        let (_tmp, data_dir, expected_root, sf_sentinel, rdb_sentinel) = build_sample_v2_datadir();

        let report = run_v2_to_v3_migration(
            data_dir.data_dir(),
            &data_dir.evmdb(),
            expected_root,
            true,
        )
        .unwrap();
        assert_eq!(report.state_root, expected_root);

        remove_mdbx_files(&data_dir.db()).unwrap();
        assert!(!data_dir.db().join("mdbx.dat").exists());
        assert!(!data_dir.db().join("mdbx.lck").exists());
        assert!(data_dir.evmdb().join(EVMDB_SUPERBLOCK_FILENAME).exists());
        assert_eq!(std::fs::read(&sf_sentinel).unwrap(), b"sf-intact");
        assert_eq!(std::fs::read(&rdb_sentinel).unwrap(), b"rdb-intact");
    }
}
