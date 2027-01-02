#![allow(missing_docs)]

use alloy_node_bindings::Reth;
use alloy_primitives::{hex, Address, U256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types_eth::TransactionRequest;
use reth_db::{
    cursor::DbCursorRO, mdbx::DatabaseArguments, open_db, open_db_read_only, table::Table, tables,
    transaction::DbTx, Database, RawTable, TableRawRow,
};
use reth_ethereum_cli::chainspec::chain_value_parser;
use reth_ethereum_primitives::{Block, EthPrimitives};
use reth_provider::{
    providers::StaticFileProvider, ChangeSetReader, ReceiptProvider, StaticFileSegment,
    StorageChangeSetReader,
};
use std::{fs, path::Path, process::Command};

mod db;
mod download;
mod import_crash;

const RETH: &str = env!("CARGO_BIN_EXE_reth");
const IMPORT_FIXTURE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/../../crates/rpc/rpc-e2e-tests/testdata/rpc-compat");

// ── Helpers ──────────────────────────────────────────────────────────────────

/// Runs `reth <args>` and returns stdout, asserting exit code 0.
///
/// Tracing is suppressed via `RUST_LOG=off` so that log lines emitted during
/// binary startup don't pollute stdout-based assertions.
#[track_caller]
fn reth_ok(args: &[&str]) -> String {
    let output = Command::new(RETH).env("RUST_LOG", "off").args(args).output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "args {args:?} failed.\nstdout: {stdout}\nstderr: {stderr}");
    stdout.into_owned()
}

/// Spawns an isolated dev-mode reth node.
///
/// Discovery is disabled and peer limits are zeroed so the node is fully
/// isolated.  Each call gets a unique temporary data directory so that
/// concurrent test runs never collide on the default `reth/dev/` path.
fn spawn_dev() -> (alloy_node_bindings::RethInstance, tempfile::TempDir) {
    let datadir = tempfile::tempdir().expect("failed to create temp dir");

    let instance = Reth::at(RETH)
        .dev()
        .disable_discovery()
        .data_dir(datadir.path())
        .args(["--max-outbound-peers", "0", "--max-inbound-peers", "0"])
        // Stopping a node waits for its KZG setup to load, which takes seconds.
        .args(["--debug.lazy-kzg-settings"])
        .spawn();

    // Return the TempDir alongside the instance so it lives as long as the node.
    (instance, datadir)
}

fn create_tar_zst_snapshot(path: &Path) {
    let file = fs::File::create(path).expect("failed to create snapshot archive");
    let encoder = zstd::Encoder::new(file, 0).expect("failed to create zstd encoder");
    let mut archive = tar::Builder::new(encoder);

    let contents = b"new snapshot data";
    let mut header = tar::Header::new_gnu();
    header.set_path("db/new.snapshot").expect("failed to set archive path");
    header.set_size(contents.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    archive.append(&header, contents.as_slice()).expect("failed to append archive file");

    let encoder = archive.into_inner().expect("failed to finish tar archive");
    encoder.finish().expect("failed to finish zstd archive");
}

// ── Original tests (from PR #22069) ──────────────────────────────────────────

#[test]
fn help() {
    let stdout = reth_ok(&["--help"]);
    assert!(stdout.contains("Usage"), "stdout: {stdout}");
    assert!(stdout.contains("node"), "stdout: {stdout}");
}

#[test]
fn version() {
    let stdout = reth_ok(&["--version"]);
    assert!(stdout.to_lowercase().contains("reth"), "stdout: {stdout}");
}

#[test]
fn node_help() {
    let stdout = reth_ok(&["node", "--help"]);
    assert!(stdout.contains("--dev"), "stdout: {stdout}");
    assert!(stdout.contains("--http"), "stdout: {stdout}");
}

#[test]
fn unknown_subcommand() {
    let output = Command::new(RETH).arg("definitely-not-a-cmd").output().unwrap();
    assert!(!output.status.success());
}

#[test]
fn unknown_flag() {
    let output = Command::new(RETH).args(["node", "--no-such-flag"]).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("--no-such-flag"), "stderr: {stderr}");
}

#[reth_concurrency::test]
async fn dev_node_eth_syncing() {
    let (reth, _datadir) = spawn_dev();
    let provider = ProviderBuilder::new().connect_http(reth.endpoint().parse().unwrap());

    reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(1)).await;

    let _syncing = provider.syncing().await.expect("eth_syncing failed");
}

// ── Subcommand --help coverage ───────────────────────────────────────────────
//
// Every registered subcommand must produce valid --help output.  This catches
// clap wiring regressions (e.g. a missing field, a conflicting arg name, or a
// broken `help_message()` call) that would otherwise only surface when a user
// runs the command.

#[test]
fn init_help() {
    let stdout = reth_ok(&["init", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn init_applies_static_file_sizes() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    let prune_config = "[prune.segments]\nreceipts = { distance = 16384 }\n";
    fs::write(
        dir.path().join("reth.toml"),
        format!("{prune_config}[static_files.blocks_per_file]\nheaders = 16384\nreceipts = 8192\n"),
    )
    .unwrap();

    reth_ok(&[
        "init",
        "--chain",
        "sepolia",
        "--datadir",
        datadir,
        "--static-files.blocks-per-file.headers",
        "10000",
    ]);

    // Reopening with the TOML settings must preserve the ranges already on disk.
    reth_ok(&["init", "--chain", "sepolia", "--datadir", datadir]);

    let files = dir.path().join("static_files");
    assert!(files.join("static_file_headers_0_9999").is_file());
    assert!(files.join("static_file_receipts_0_8191").is_file());
    assert!(files.join("static_file_transactions_0_499999").is_file());

    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("reth.toml"), prune_config).unwrap();
    reth_ok(&["init", "--chain", "sepolia", "--datadir", dir.path().to_str().unwrap()]);
    assert!(dir.path().join("static_files/static_file_receipts_0_4095").is_file());
}

#[test]
fn init_state_help() {
    let stdout = reth_ok(&["init-state", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn import_help() {
    let stdout = reth_ok(&["import", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn import_multiple_files_after_lookup_checkpoint_rewind() {
    let fixture = Path::new(IMPORT_FIXTURE);
    let genesis = fixture.join("genesis.json");
    let chain = genesis.to_str().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();

    let blocks = fs::read(fixture.join("chain.rlp")).unwrap();
    let mut remaining = blocks.as_slice();
    let mut write_next = |name, count| {
        let start = remaining;
        for _ in 0..count {
            <Block as reth_primitives_traits::Block>::decode_sealed(&mut remaining).unwrap();
        }
        let path = dir.path().join(name);
        fs::write(&path, &start[..start.len() - remaining.len()]).unwrap();
        path
    };
    let prefix = write_next("1-8.rlp", 8);
    let first = write_next("9-20.rlp", 12);
    let second = write_next("21-30.rlp", 10);

    let run = |command, args: &[&str]| {
        let mut command =
            vec![command, "--chain", chain, "--datadir", datadir, "--db.growth-step=2MB"];
        command.extend_from_slice(args);
        reth_ok(&command)
    };
    run("import", &["--storage.v2=true", prefix.to_str().unwrap()]);
    // The next import re-indexes the first 28 transactions, which must not count as imported.
    run(
        "db",
        &["stage-checkpoints", "set", "--stage", "transaction-lookup", "--block-number", "0"],
    );
    let output = run(
        "import",
        &[
            "--color=never",
            "--log.stdout.filter=reth::cli=info",
            first.to_str().unwrap(),
            second.to_str().unwrap(),
        ],
    );
    let (_, counts) = output.trim_end().rsplit_once("Import complete. Total: ").unwrap();
    assert_eq!(counts, "22/22 blocks, 75/75 transactions");
}

fn write_import_blocks(datadir: &Path, count: usize, mut edit: impl FnMut(&mut Block)) {
    let blocks = fs::read(Path::new(IMPORT_FIXTURE).join("chain.rlp")).unwrap();
    let mut remaining = blocks.as_slice();
    let mut encoded = Vec::new();
    let mut parent = None;
    for _ in 0..count {
        let mut block = Block::decode_sealed(&mut remaining).unwrap().into_inner();
        if let Some(hash) = parent {
            block.header.parent_hash = hash;
        }
        edit(&mut block);
        parent = Some(block.header.hash_slow());
        Block::rlp_encode_from_parts(&block.header, &block.body, &mut encoded);
    }
    fs::write(datadir.join("blocks.rlp"), encoded).unwrap();
}

fn assert_import_prefix(datadir: &Path, height: u64, bad: u64, counts: &str) {
    let stdout = reth_ok(&[
        "import",
        "--chain",
        Path::new(IMPORT_FIXTURE).join("genesis.json").to_str().unwrap(),
        "--datadir",
        datadir.to_str().unwrap(),
        "--color=never",
        "--log.stdout.filter=reth::cli=info",
        datadir.join("blocks.rlp").to_str().unwrap(),
        // The importer must stop before opening the next file.
        datadir.join("missing.rlp").to_str().unwrap(),
    ]);
    let (_, stop) = stdout.split_once("Stopped at last valid block ").unwrap();
    assert_eq!(
        stop.split_once(" in file: ").unwrap().0,
        format!("{height} due to invalid block {bad}")
    );
    assert_eq!(stdout.trim_end().rsplit_once("Import complete. Total: ").unwrap().1, counts);

    assert_stage_heights(datadir, &["Headers", "Execution", "MerkleExecute", "Finish"], height);
}

fn assert_stage_heights(datadir: &Path, stages: &[&str], height: u64) {
    let db = open_db(datadir.join("db"), DatabaseArguments::test()).unwrap();
    let tx = db.tx().unwrap();
    for &stage in stages {
        assert_eq!(
            tx.get::<tables::StageCheckpoints>(stage.into()).unwrap().unwrap().block_number,
            height,
            "{stage}"
        );
    }
}

#[test]
fn import_retains_valid_prefix_on_execution_error() {
    for (bad, counts) in
        [(20, "19/21 blocks, 64/71 transactions"), (19, "18/21 blocks, 61/71 transactions")]
    {
        let dir = tempfile::tempdir().unwrap();
        if bad == 19 {
            // Execution has already committed the rejected block's parent. Finish still lags.
            fs::write(dir.path().join("reth.toml"), "[stages.execution]\nmax_blocks = 1\n")
                .unwrap();
        }
        write_import_blocks(dir.path(), 21, |block| {
            if block.header.number == bad {
                block.header.receipts_root[0] ^= 1;
            }
        });
        assert_import_prefix(dir.path(), bad - 1, bad, counts);
    }
}

#[test]
fn import_retains_valid_prefix_on_bad_roots() {
    let dir = tempfile::tempdir().unwrap();
    write_import_blocks(dir.path(), 20, |block| {
        if block.header.number >= 19 {
            block.header.state_root[0] ^= 1;
        }
    });
    assert_import_prefix(dir.path(), 18, 19, "18/20 blocks, 61/68 transactions");
}

#[test]
fn import_unwind_below_current_chunk() {
    let dir = tempfile::tempdir().unwrap();
    write_import_blocks(dir.path(), 19, |_| {});
    reth_ok(&[
        "import",
        "--chain",
        Path::new(IMPORT_FIXTURE).join("genesis.json").to_str().unwrap(),
        "--datadir",
        dir.path().to_str().unwrap(),
        "--no-state",
        dir.path().join("blocks.rlp").to_str().unwrap(),
    ]);

    // Only block 20 enters the next chunk. After unwinding to genesis, it cannot replay 1–19.
    write_import_blocks(dir.path(), 20, |block| {
        if block.header.number == 20 {
            block.header.state_root[0] ^= 1;
        }
    });
    assert_import_prefix(dir.path(), 0, 20, "0/1 blocks, 0/4 transactions");
}

fn strict_import(
    count: usize,
    config: Option<&str>,
    flag: &str,
    edit: impl FnMut(&mut Block),
) -> (tempfile::TempDir, std::process::Output) {
    let dir = tempfile::tempdir().unwrap();
    if let Some(config) = config {
        fs::write(dir.path().join("reth.toml"), config).unwrap();
    }
    write_import_blocks(dir.path(), count, edit);
    let output = Command::new(RETH)
        .args(["import", "--fail-on-invalid-block", "--db.growth-step=2MB", "--color=never", flag])
        .arg("--chain")
        .arg(Path::new(IMPORT_FIXTURE).join("genesis.json"))
        .arg("--datadir")
        .arg(dir.path())
        .arg(dir.path().join("blocks.rlp"))
        .output()
        .unwrap();
    (dir, output)
}

#[test]
fn import_checks_intermediate_state_roots_in_strict_mode() {
    let (_, output) = strict_import(3, None, "--log.stdout.filter=sync::pipeline=error", |_| {});
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    for (count, bad_state, bad_receipts, stage, height) in [
        (3, 2, None, "MerkleExecute", 2),
        // Receipts roots are checked from block 9 (Byzantium) in this fixture.
        (12, 10, Some(11), "MerkleExecute", 10),
        (12, 11, Some(10), "Execution", 10),
    ] {
        let (dir, output) =
            strict_import(count, None, "--log.stdout.filter=sync::pipeline=error", |block| {
                if block.header.number == bad_state {
                    block.header.state_root[0] ^= 1;
                }
                if Some(block.header.number) == bad_receipts {
                    block.header.receipts_root[0] ^= 1;
                }
            });
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8_lossy(&output.stderr).lines().next(),
            Some("Error: unexpected unwind")
        );
        let (prefix, fields) = stdout.split_once(" bad_block=").unwrap();
        assert_eq!(prefix.rsplit_once("stage=").unwrap().1, stage);
        assert_eq!(fields.split_whitespace().next().unwrap().parse::<u64>().unwrap(), height);
        assert_stage_heights(dir.path(), &["Headers", "Execution", "MerkleExecute"], height - 1);
    }
}

#[test]
fn import_strict_with_filtered_receipts() {
    let config = "[prune]\nminimum_pruning_distance = 1\n[prune.segments.receipts_log_filter]\n\
                  '0x7dcd17433742f4c0ca53122ab541d0ba67fc27df' = { before = 0 }\n";
    let (dir, output) = strict_import(6, Some(config), "--storage.v2=false", |_| {});
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));

    // Only transactions with matching logs retain their receipts outside the pruning distance.
    let db = open_db(dir.path().join("db"), DatabaseArguments::test()).unwrap();
    let tx = db.tx().unwrap();
    assert!(tx.get::<tables::Receipts>(6).unwrap().is_some());
    assert!(tx.get::<tables::Receipts>(7).unwrap().is_none());
    assert!(tx.get::<tables::Receipts>(11).unwrap().is_some());
}

fn strict_import_ok(count: usize, storage: &str) -> tempfile::TempDir {
    let (dir, output) = strict_import(count, None, storage, |_| {});
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    dir
}

fn strict_import_args<'a>(genesis: &'a Path, dir: &'a Path, storage: &'a str) -> [&'a str; 6] {
    let chain = genesis.to_str().unwrap();
    let datadir = dir.to_str().unwrap();
    ["--chain", chain, "--datadir", datadir, "--db.growth-step=2MB", storage]
}

fn table_rows<T: Table>(tx: &impl DbTx) -> Vec<TableRawRow<T>> {
    tx.cursor_read::<RawTable<T>>().unwrap().walk(None).unwrap().collect::<Result<_, _>>().unwrap()
}

#[test]
fn import_strict_resumes_after_process_kill() {
    let genesis = Path::new(IMPORT_FIXTURE).join("genesis.json");
    if let Some(dir) = std::env::var_os(import_crash::CHILD_DATADIR) {
        import_crash::run_until_interruption(Path::new(&dir), &genesis);
        panic!("import passed the interruption point");
    }
    let v1 = "--storage.v2=false";
    let v2 = "--storage.v2=true";
    let [v1_control, v2_control] = [v1, v2].map(|storage| strict_import_ok(33, storage));
    let blocks = fs::read(v1_control.path().join("blocks.rlp")).unwrap();
    for (storage, reference, published_receipts) in
        [(v1, &v1_control, false), (v2, &v2_control, false), (v2, &v2_control, true)]
    {
        let dir = tempfile::tempdir().unwrap();
        write_import_blocks(dir.path(), 32, |_| {});
        let file = dir.path().join("blocks.rlp");
        let tail = &blocks[fs::read(&file).unwrap().len()..];
        let common = strict_import_args(&genesis, dir.path(), storage);
        reth_ok(&[&["init"][..], &common].concat());
        let args = [&["import", "--fail-on-invalid-block"][..], &common, &[file.to_str().unwrap()]]
            .concat();

        import_crash::kill_at_checkpoint(dir.path());
        let db = open_db_read_only(dir.path().join("db"), DatabaseArguments::test()).unwrap();
        let tx = db.tx().unwrap();
        for stage in ["Execution", "MerkleExecute"] {
            assert_eq!(
                tx.get::<tables::StageCheckpoints>(stage.into()).unwrap().unwrap().block_number,
                2
            );
        }
        assert!(tx.entries::<tables::Receipts>().unwrap() > 0);
        if storage == v2 {
            assert!(tx.entries::<tables::AccountChangeSets>().unwrap() > 0);
            assert!(tx.entries::<tables::StorageChangeSets>().unwrap() > 0);
        }
        drop(tx);
        drop(db);

        // Model a restart after only the receipts segment was published.
        if published_receipts {
            let prefix = strict_import_ok(2, storage);
            copy_receipt_files(prefix.path(), dir.path());
        }

        // Startup checks the interrupted database. The remaining RLP starts after its header tip.
        fs::write(&file, tail).unwrap();
        reth_ok(&args);
        assert_stage_heights(dir.path(), &["Headers", "Execution", "MerkleExecute", "Finish"], 33);
        let state = |dir: &Path| {
            let db = open_db_read_only(dir.join("db"), DatabaseArguments::test()).unwrap();
            let tx = db.tx().unwrap();
            assert_eq!(tx.entries::<tables::Receipts>().unwrap(), 0);
            if storage == v2 {
                assert_eq!(tx.entries::<tables::AccountChangeSets>().unwrap(), 0);
                assert_eq!(tx.entries::<tables::StorageChangeSets>().unwrap(), 0);
            }
            (
                table_rows::<tables::HashedAccounts>(&tx),
                table_rows::<tables::HashedStorages>(&tx),
                table_rows::<tables::AccountsTrie>(&tx),
                table_rows::<tables::StoragesTrie>(&tx),
            )
        };
        assert_eq!(state(dir.path()), state(reference.path()));
        let files = [dir.path(), reference.path()].map(|dir| {
            StaticFileProvider::<EthPrimitives>::read_only(dir.join("static_files")).unwrap()
        });
        let [actual, expected] = files.each_ref().map(|files| {
            let last_tx = files.get_highest_static_file_tx(StaticFileSegment::Receipts).unwrap();
            files.receipts_by_tx_range(0..=last_tx).unwrap()
        });
        assert_eq!(actual, expected, "{storage} receipts");
        if storage == v2 {
            for block in 1..=33 {
                let [actual, expected] = files.each_ref().map(|files| {
                    (
                        files.account_block_changeset(block).unwrap(),
                        files.storage_changeset(block).unwrap(),
                    )
                });
                assert_eq!(actual, expected, "changesets at block {block}");
            }
        }
    }
}

fn copy_receipt_files(from: &Path, to: &Path) {
    for entry in fs::read_dir(from.join("static_files")).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_str().unwrap().starts_with("static_file_receipts_") {
            fs::copy(entry.path(), to.join("static_files").join(entry.file_name())).unwrap();
        }
    }
}

#[test]
fn import_strict_unwinds_when_receipts_lag() {
    let storage = "--storage.v2=true";
    let prefix = strict_import_ok(8, storage);
    let dir = strict_import_ok(20, storage);

    // Model lost receipt writes with the changesets needed to unwind still available.
    copy_receipt_files(prefix.path(), dir.path());
    let genesis = Path::new(IMPORT_FIXTURE).join("genesis.json");
    let common = strict_import_args(&genesis, dir.path(), storage);
    reth_ok(&[&["init"][..], &common].concat());
    assert_stage_heights(dir.path(), &["Headers", "Execution", "MerkleExecute", "Finish"], 8);
}

#[test]
fn import_era_help() {
    let stdout = reth_ok(&["import-era", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn import_era_requires_checksums_unless_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    let files = dir.path().join("ere-export");
    let common = ["--chain", "dev", "--datadir", datadir];
    reth_ok(&[&["init"][..], &common].concat());
    // `export-era` writes no `checksums.txt`.
    reth_ok(&[&["export-era", "--file-type", "ere"][..], &common].concat());

    let import = [&["import-era", "--path", files.to_str().unwrap()][..], &common].concat();
    let output = Command::new(RETH).env("RUST_LOG", "off").args(&import).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("Missing file `checksums.txt` in the `dir`"), "stderr: {stderr}");

    let import = [&import[..], &["--skip-checksums"]].concat();
    reth_ok(&import);

    let file = std::fs::read_dir(&files).unwrap().next().unwrap().unwrap().path();
    std::fs::write(&file, []).unwrap();
    let output = Command::new(RETH).env("RUST_LOG", "off").args(&import).output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains(&format!("Empty ERA file {}", file.display())), "stderr: {stderr}");
}

#[test]
fn export_era_help() {
    let stdout = reth_ok(&["export-era", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn export_era_defaults_start_at_custom_genesis() {
    let mut genesis =
        serde_json::from_str::<serde_json::Value>(&reth_ok(&["dump-genesis", "--chain", "dev"]))
            .unwrap();
    genesis["number"] = "0x2710".into();
    let chain = genesis.to_string();
    let chain_spec = chain_value_parser(&chain).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();

    reth_ok(&["init", "--chain", &chain, "--datadir", datadir]);
    reth_ok(&["export-era", "--chain", &chain, "--datadir", datadir, "--file-type", "ere"]);

    let hash = hex::encode(&chain_spec.genesis_hash()[..4]);
    let file_name = format!("{}-00001-{hash}-noproofs.ere", chain_spec.chain);
    let file = dir.path().join("ere-export").join(file_name);
    assert!(file.is_file(), "expected {file:?} for genesis block 10000");
}

#[test]
fn dump_genesis_help() {
    let stdout = reth_ok(&["dump-genesis", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn db_help() {
    let stdout = reth_ok(&["db", "--help"]);
    assert!(stdout.contains("stats"), "stdout: {stdout}");
}

#[test]
fn migrate_v2_and_reopen_at_nonzero_genesis() {
    let genesis_json = reth_ok(&["dump-genesis", "--chain", "dev"]);
    let genesis: serde_json::Value = serde_json::from_str(&genesis_json).unwrap();

    for block in [500_000, 500_010] {
        let tempdir = tempfile::tempdir().unwrap();
        let chain_path = tempdir.path().join("genesis.json");
        let datadir_path = tempdir.path().join("data");
        let chain = chain_path.to_str().unwrap();
        let datadir = datadir_path.to_str().unwrap();

        let mut genesis = genesis.clone();
        genesis["number"] = format!("0x{block:x}").into();
        fs::write(&chain_path, serde_json::to_vec(&genesis).unwrap()).unwrap();

        reth_ok(&["init", "--chain", chain, "--datadir", datadir, "--storage.v2=false"]);
        reth_ok(&["db", "--chain", chain, "--datadir", datadir, "migrate-v2"]);
        // Opening for write runs the static-file consistency check used on startup.
        reth_ok(&["init", "--chain", chain, "--datadir", datadir]);
        let settings = reth_ok(&["db", "--chain", chain, "--datadir", datadir, "settings", "get"]);
        assert!(settings.contains("storage_v2: true"), "block {block}: {settings}");
    }
}

#[test]
fn stage_help() {
    let stdout = reth_ok(&["stage", "--help"]);
    assert!(stdout.contains("run"), "stdout: {stdout}");
}

#[test]
fn p2p_help() {
    let stdout = reth_ok(&["p2p", "--help"]);
    assert!(stdout.contains("header"), "stdout: {stdout}");
}

#[test]
fn config_help() {
    let stdout = reth_ok(&["config", "--help"]);
    assert!(stdout.contains("--default"), "stdout: {stdout}");
}

#[test]
fn prune_help() {
    let stdout = reth_ok(&["prune", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn download_help() {
    let stdout = reth_ok(&["download", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
    assert!(stdout.contains("--force"), "stdout: {stdout}");
}

#[test]
fn download_force_removes_only_snapshot_paths() {
    let tempdir = tempfile::tempdir().expect("failed to create temp dir");
    let datadir = tempdir.path().join("datadir");
    let archive_path = tempdir.path().join("snapshot.tar.zst");

    fs::create_dir_all(datadir.join("db")).expect("failed to create old db dir");
    fs::create_dir_all(datadir.join("rocksdb")).expect("failed to create old rocksdb dir");
    fs::create_dir_all(datadir.join("static_files")).expect("failed to create old static dir");
    fs::create_dir_all(datadir.join("custom-dir")).expect("failed to create custom dir");
    fs::write(datadir.join("db/old.mdbx"), b"old db").expect("failed to write old db file");
    fs::write(datadir.join("rocksdb/old"), b"old rocksdb").expect("failed to write old rocksdb");
    fs::write(datadir.join("static_files/old"), b"old static")
        .expect("failed to write old static file");
    fs::write(datadir.join("reth.toml"), b"old config").expect("failed to write old config");
    fs::write(datadir.join("discovery-secret"), b"secret").expect("failed to write secret");
    fs::write(datadir.join("known-peers.json"), br#"["peer"]"#)
        .expect("failed to write known peers");
    fs::write(datadir.join("custom-file"), b"custom").expect("failed to write custom file");
    fs::write(datadir.join("custom-dir/file"), b"custom dir")
        .expect("failed to write custom dir file");
    create_tar_zst_snapshot(&archive_path);

    let datadir_arg = datadir.to_str().expect("datadir should be utf8");
    let archive_url = format!("file://{}", archive_path.display());
    reth_ok(&["download", "--datadir", datadir_arg, "--url", &archive_url, "--force"]);

    assert_eq!(
        fs::read(datadir.join("db/new.snapshot")).expect("missing extracted snapshot file"),
        b"new snapshot data"
    );
    assert!(!datadir.join("db/old.mdbx").exists(), "old db file should be removed");
    assert!(!datadir.join("rocksdb/old").exists(), "old rocksdb file should be removed");
    assert!(!datadir.join("static_files/old").exists(), "old static file should be removed");
    assert!(!datadir.join("reth.toml").exists(), "old config file should be removed");
    assert_eq!(
        fs::read(datadir.join("discovery-secret")).expect("missing preserved discovery secret"),
        b"secret"
    );
    assert_eq!(
        fs::read(datadir.join("known-peers.json")).expect("missing preserved known peers"),
        br#"["peer"]"#
    );
    assert_eq!(fs::read(datadir.join("custom-file")).expect("missing custom file"), b"custom");
    assert_eq!(
        fs::read(datadir.join("custom-dir/file")).expect("missing custom dir file"),
        b"custom dir"
    );
}

#[test]
fn re_execute_help() {
    let stdout = reth_ok(&["re-execute", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

// ── `config --default` outputs valid TOML ────────────────────────────────────

#[test]
fn config_default_valid_toml() {
    let stdout = reth_ok(&["config", "--default"]);

    let parsed: toml::Value =
        toml::from_str(&stdout).expect("config --default did not produce valid TOML");

    // The default config must contain the [stages] table — this is the heart of
    // the pipeline configuration and its absence would indicate a serialization
    // regression.
    assert!(parsed.get("stages").is_some(), "missing [stages] in config output");
}

// ── `dump-genesis` outputs valid JSON ────────────────────────────────────────

#[test]
fn dump_genesis_mainnet_valid_json() {
    let stdout = reth_ok(&["dump-genesis"]);

    let genesis: serde_json::Value =
        serde_json::from_str(&stdout).expect("dump-genesis did not produce valid JSON");

    assert!(genesis.get("nonce").is_some(), "missing nonce in genesis JSON");
    assert!(genesis.get("alloc").is_some(), "missing alloc in genesis JSON");
}

#[test]
fn dump_genesis_sepolia_round_trip() {
    // Logging stays enabled to check that the export is the only thing written to stdout.
    let output = Command::new(RETH)
        .env("RUST_LOG", "reth::cli=info")
        .args(["dump-genesis", "--chain", "sepolia"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8(output.stdout).unwrap();
    let restored = chain_value_parser(&stdout).unwrap();
    let builtin = chain_value_parser("sepolia").unwrap();

    assert_eq!(restored.chain, builtin.chain);
    assert_eq!(restored.genesis_hash(), builtin.genesis_hash());
    assert_eq!(restored.hardforks, builtin.hardforks);
    assert_eq!(restored.paris_block_and_final_difficulty, builtin.paris_block_and_final_difficulty);
}

#[test]
fn dump_genesis_keeps_custom_chain_fields() {
    let mut genesis = serde_json::from_str::<serde_json::Value>(&reth_ok(&[
        "dump-genesis",
        "--chain",
        "sepolia",
    ]))
    .unwrap();
    genesis["config"]["chainId"] = 12345.into();
    genesis["config"]["customFork"] = serde_json::json!({"activation": 42});
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("genesis.json");
    fs::write(&path, genesis.to_string()).unwrap();

    let stdout = reth_ok(&["dump-genesis", "--chain", path.to_str().unwrap()]);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&stdout).unwrap(), genesis);
}

// ── Dev node: send transaction round-trip ────────────────────────────────────
//
// Exercises the full pipeline: RPC submission → mempool → sealing → execution →
// receipt retrieval.  Uses the pre-funded dev account so no genesis customization
// is required.

#[reth_concurrency::test]
async fn dev_node_send_tx_and_mine() {
    let (reth, _datadir) = spawn_dev();
    let provider = ProviderBuilder::new().connect_http(reth.endpoint().parse().unwrap());

    reth_concurrency::_async::time::sleep(std::time::Duration::from_secs(1)).await;

    // Dev mode pre-funds the first dev account.
    let accounts = provider.get_accounts().await.expect("eth_accounts failed");
    assert!(!accounts.is_empty(), "dev node should expose at least one account");

    let sender = accounts[0];
    let recipient = Address::with_last_byte(0x42);

    let tx = TransactionRequest::default().from(sender).to(recipient).value(U256::from(1_000_000));

    let tx_hash = provider.send_transaction(tx).await.expect("eth_sendTransaction failed");

    // In dev/instant-mine mode the node seals a block for each transaction, so
    // the receipt becomes available almost immediately.
    let receipt = tx_hash.get_receipt().await.expect("failed to get receipt");

    assert!(receipt.status(), "transaction should have succeeded");
    assert_eq!(receipt.to, Some(recipient));
    assert!(receipt.block_number.unwrap() > 0, "receipt should be in a mined block");

    // Verify the transfer actually mutated state.
    let balance = provider.get_balance(recipient).await.expect("eth_getBalance failed");
    assert_eq!(balance, U256::from(1_000_000));
}

const fn main() {}
