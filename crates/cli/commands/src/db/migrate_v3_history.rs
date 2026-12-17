//! `reth db migrate-v3-history` command and `--storage.v3-history` startup auto-migration
//! helper.
//!
//! Streams all 6 static file segments (`Headers`, `Transactions`, `Receipts`,
//! `TransactionSenders`, `AccountChangeSets`, `StorageChangeSets`) and cross-checks
//! `TransactionHashNumbers` from v2 (`static_files/` + `rocksdb/`) into `$datadir/evmdb-archive`
//! via [`reth_evmdb_archive::migrate_v2_to_v3_history`], leaving `static_files/`, `rocksdb/`,
//! and MDBX untouched.

use crate::common::CliNodeTypes;
use clap::Parser;
use reth_db_api::table::Value;
use reth_ethereum_primitives::EthPrimitives;
use reth_evmdb_archive::{
    migrate_v2_to_v3_history, migrate_v2_to_v3_history_with_config, ArchiveConfig,
    ArchiveMigrationReport, ARCHIVE_MANIFEST_FILENAME,
};
use reth_node_core::dirs::{ChainPath, DataDirPath};
use reth_primitives_traits::NodePrimitives;
use std::path::{Path, PathBuf};
use tracing::info;

/// `reth db migrate-v3-history` command for migrating v2 static files and history indices to
/// `evmdb-archive` (`--storage.v3-history`).
#[derive(Debug, Parser)]
pub struct Command {
    /// Target directory for `evmdb-archive`. Defaults to `<datadir>/evmdb-archive`.
    #[arg(long, value_name = "PATH")]
    pub archive_dir: Option<PathBuf>,

    /// Disable `O_DIRECT` when writing archive files (useful on filesystems without direct I/O).
    #[arg(long, default_value_t = false)]
    pub no_o_direct: bool,

    /// Disable Linux `io_uring` and use `pread`/`pwrite` instead.
    #[arg(long, default_value_t = false)]
    pub no_io_uring: bool,
}

impl Command {
    /// Execute the v2 (`static_files/` + `rocksdb/`) -> v3-history (`evmdb-archive`) migration.
    pub async fn execute<N: CliNodeTypes>(
        self,
        data_dir: &ChainPath<DataDirPath>,
    ) -> eyre::Result<()>
    where
        N::Primitives: NodePrimitives<BlockHeader: Value, SignedTx: Value, Receipt: Value>,
    {
        let archive_dir = self.archive_dir.unwrap_or_else(|| data_dir.evmdb_archive());
        let report = run_v2_to_v3_history_migration::<N::Primitives>(
            &data_dir.static_files(),
            &data_dir.rocksdb(),
            &archive_dir,
            self.no_o_direct,
            self.no_io_uring,
        )?;

        println!("v2 -> v3-history (evmdb-archive) migration complete:");
        println!("  archive dir:      {}", archive_dir.display());
        println!("  blocks migrated:  {}", report.blocks_migrated);
        println!("  txs migrated:     {}", report.txs_migrated);
        println!("  account changes:  {}", report.account_changes_migrated);
        println!("  storage changes:  {}", report.storage_changes_migrated);
        if let Some(tip) = report.tip_block {
            println!("  tip block:        {tip}");
        }
        println!("  disk bytes:       {}", report.disk_bytes);
        println!("  elapsed:          {:.2?}", report.elapsed);

        Ok(())
    }
}

/// Runs v2 -> v3-history migration, cleaning up a freshly created incomplete `manifest.sb` if
/// migration fails so subsequent runs can retry cleanly.
fn run_v2_to_v3_history_migration<N>(
    static_files_dir: &Path,
    rocksdb_dir: &Path,
    archive_dir: &Path,
    no_o_direct: bool,
    no_io_uring: bool,
) -> eyre::Result<ArchiveMigrationReport>
where
    N: NodePrimitives,
    N::BlockHeader: Value,
    N::SignedTx: Value,
    N::Receipt: Value,
{
    let manifest_path = archive_dir.join(ARCHIVE_MANIFEST_FILENAME);
    let had_manifest = manifest_path.exists();

    let res = if no_o_direct || no_io_uring {
        let cfg = ArchiveConfig::default()
            .with_o_direct(!no_o_direct)
            .with_prefer_io_uring(!no_io_uring);
        migrate_v2_to_v3_history_with_config::<N>(static_files_dir, rocksdb_dir, archive_dir, cfg)
    } else {
        migrate_v2_to_v3_history::<N>(static_files_dir, rocksdb_dir, archive_dir)
    };

    match res {
        Ok(report) => Ok(report),
        Err(err) => {
            if !had_manifest && manifest_path.exists() {
                let _ = std::fs::remove_file(&manifest_path);
            }
            Err(err.into())
        }
    }
}

/// Node startup auto-migration helper for `--storage.v3-history`.
///
/// When `--storage.v3-history` is enabled and `$datadir/evmdb-archive/manifest.sb` does not exist
/// while `$datadir/static_files` contains existing v2 static files, automatically migrates v2
/// static files and history indices into `$datadir/evmdb-archive`, leaving `static_files/`,
/// `rocksdb/`, and MDBX untouched.
pub fn maybe_auto_migrate_v2_to_v3_history(
    data_dir: &ChainPath<DataDirPath>,
) -> eyre::Result<Option<ArchiveMigrationReport>> {
    let archive_dir = data_dir.evmdb_archive();
    let manifest_path = archive_dir.join(ARCHIVE_MANIFEST_FILENAME);
    let static_files_dir = data_dir.static_files();

    if manifest_path.exists() || !dir_has_files(&static_files_dir) {
        return Ok(None);
    }

    info!(
        target: "reth::cli",
        src_static = %static_files_dir.display(),
        src_rocksdb = %data_dir.rocksdb().display(),
        dst = %archive_dir.display(),
        "--storage.v3-history enabled on v2 datadir without evmdb-archive manifest; running automatic v2 -> v3-history migration"
    );

    let report = run_v2_to_v3_history_migration::<EthPrimitives>(
        &static_files_dir,
        &data_dir.rocksdb(),
        &archive_dir,
        false,
        false,
    )?;

    info!(
        target: "reth::cli",
        blocks_migrated = report.blocks_migrated,
        txs_migrated = report.txs_migrated,
        account_changes_migrated = report.account_changes_migrated,
        storage_changes_migrated = report.storage_changes_migrated,
        disk_bytes = report.disk_bytes,
        elapsed = ?report.elapsed,
        "Automatic v2 -> v3-history (evmdb-archive) migration complete (static_files/ and rocksdb/ untouched)"
    );

    Ok(Some(report))
}

fn dir_has_files(dir: &Path) -> bool {
    std::fs::read_dir(dir).ok().is_some_and(|mut entries| entries.next().is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_migrate_v3_history_cli_flags() {
        let cmd = Command::try_parse_from(["migrate-v3-history"]).unwrap();
        assert!(cmd.archive_dir.is_none());
        assert!(!cmd.no_o_direct);
        assert!(!cmd.no_io_uring);

        let cmd = Command::try_parse_from([
            "migrate-v3-history",
            "--archive-dir",
            "/tmp/custom-archive",
            "--no-o-direct",
            "--no-io-uring",
        ])
        .unwrap();
        assert_eq!(cmd.archive_dir, Some(PathBuf::from("/tmp/custom-archive")));
        assert!(cmd.no_o_direct);
        assert!(cmd.no_io_uring);
    }
}
