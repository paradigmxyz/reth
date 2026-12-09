#![allow(missing_docs)]

use alloy_node_bindings::Reth;
use alloy_primitives::{Address, U256};
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_types_eth::TransactionRequest;
use reth_db::{
    mdbx::DatabaseArguments,
    open_db,
    tables::{Metadata, StageCheckpoints},
    transaction::{DbTx, DbTxMut},
    Database,
};
use reth_ethereum_cli::chainspec::chain_value_parser;
use reth_ethereum_primitives::{Block, EthPrimitives};
use reth_provider::{
    metadata::keys::{IMPORT_VALID_PREFIX, PIPELINE_UNWIND},
    providers::StaticFileProvider,
    PipelineUnwind, StaticFileSegment,
};
use std::{fs, path::Path, process::Command};

mod db;
mod download;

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

#[tokio::test]
async fn dev_node_eth_syncing() {
    let (reth, _datadir) = spawn_dev();
    let provider = ProviderBuilder::new().connect_http(reth.endpoint().parse().unwrap());

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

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

fn assert_import(datadir: &Path, flags: &[&str], height: u64, counts: &str) -> String {
    let genesis = Path::new(IMPORT_FIXTURE).join("genesis.json");
    let input = datadir.join("blocks.rlp");
    let mut args = vec![
        "import",
        "--chain",
        genesis.to_str().unwrap(),
        "--datadir",
        datadir.to_str().unwrap(),
        "--color=never",
        "--log.stdout.filter=reth::cli=info",
    ];
    args.extend_from_slice(flags);
    args.push(input.to_str().unwrap());
    let stdout = reth_ok(&args);
    assert_eq!(stdout.trim_end().rsplit_once("Import complete. Total: ").unwrap().1, counts);

    let db = open_db(datadir.join("db"), DatabaseArguments::test()).unwrap();
    let tx = db.tx().unwrap();
    let checkpoint = |stage: &str| {
        tx.get::<StageCheckpoints>(stage.into()).unwrap().map(|checkpoint| checkpoint.block_number)
    };
    assert_eq!(checkpoint("Finish"), Some(height));
    if !flags.contains(&"--no-state") {
        for stage in ["Execution", "MerkleExecute", "IndexAccountHistory", "IndexStorageHistory"] {
            assert_eq!(checkpoint(stage), Some(height), "{stage}");
        }
    }
    for key in [PIPELINE_UNWIND, IMPORT_VALID_PREFIX] {
        assert_eq!(tx.get::<Metadata>(key.to_owned()).unwrap(), None);
    }
    stdout
}

#[test]
fn import_retains_valid_prefix_on_execution_error() {
    let dir = tempfile::tempdir().unwrap();
    write_import_blocks(dir.path(), 21, |block| {
        if block.header.number == 20 {
            block.header.receipts_root[0] ^= 1;
        }
    });

    assert_import(dir.path(), &[], 19, "19/21 blocks, 64/71 transactions");

    // Recreate an interrupted unwind with the bad header still in storage.
    assert_import(dir.path(), &["--no-state"], 21, "2/2 blocks, 7/7 transactions");
    let unwind = PipelineUnwind {
        target: 19,
        stages: ["Headers", "Bodies", "SenderRecovery", "TransactionLookup", "Finish"]
            .map(String::from)
            .into(),
        bad_block: Some(20),
    };
    put_import_metadata(dir.path(), PIPELINE_UNWIND, serde_json::to_vec(&unwind).unwrap());
    assert_import(dir.path(), &[], 19, "0/2 blocks, 0/7 transactions");
}

fn prefix_record(block: &Block) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "parent": { "number": block.header.number - 1, "hash": block.header.parent_hash },
        "rejected": block.header.hash_slow(),
        "no_state": false,
    }))
    .unwrap()
}

fn put_import_metadata(datadir: &Path, key: &str, bytes: Vec<u8>) {
    open_db(datadir.join("db"), DatabaseArguments::test())
        .unwrap()
        .update(|tx| tx.put::<Metadata>(key.to_owned(), bytes))
        .unwrap()
        .unwrap();
}

#[test]
fn import_retains_valid_prefix_on_bad_roots() {
    for (first_bad, counts) in
        [(18, "17/20 blocks, 58/68 transactions"), (19, "18/20 blocks, 61/68 transactions")]
    {
        let dir = tempfile::tempdir().unwrap();
        write_import_blocks(dir.path(), 20, |block| {
            if block.header.number == first_bad || block.header.number == 20 {
                block.header.state_root[0] ^= 1;
            }
        });
        assert_import(dir.path(), &[], first_bad - 1, counts);
    }
}

#[test]
fn import_resumes_with_execution_behind() {
    for bad in [20, 19] {
        let dir = tempfile::tempdir().unwrap();
        let datadir = dir.path();
        let mut recovery = None;
        write_import_blocks(datadir, 21, |block| {
            if block.header.number >= bad {
                block.header.state_root[0] ^= 1;
            }
            if block.header.number == 20 {
                recovery = Some(prefix_record(block));
            }
        });
        assert_import(datadir, &["--no-state"], 21, "21/21 blocks, 71/71 transactions");

        let blocks = datadir.join("blocks.rlp");
        if bad == 20 {
            // State rewound to genesis, generic unwind record cleared, replay not yet started.
            let bytes = recovery.unwrap();
            open_db(datadir.join("db"), DatabaseArguments::test())
                .unwrap()
                .update(|tx| {
                    for (stage, height) in [("Headers", 21), ("Bodies", 21), ("Execution", 0)] {
                        assert_eq!(
                            tx.get::<StageCheckpoints>(stage.into())?.map(|cp| cp.block_number),
                            Some(height)
                        );
                    }
                    tx.put::<Metadata>(IMPORT_VALID_PREFIX.to_owned(), bytes)
                })
                .unwrap()
                .unwrap();
            fs::write(blocks, []).unwrap();
            assert_import(datadir, &[], 19, "0/0 blocks, 0/0 transactions");
        } else {
            put_import_metadata(datadir, IMPORT_VALID_PREFIX, recovery.unwrap());
            // Recovery rejects block 19 before decoding the replacement chain or opening file two.
            fs::remove_file(blocks).unwrap();
            let replacement = Path::new(IMPORT_FIXTURE).join("chain.rlp");
            let stdout = assert_import(
                datadir,
                &[replacement.to_str().unwrap()],
                18,
                "0/0 blocks, 0/0 transactions",
            );
            let (_, stop) = stdout.split_once("Stopped at last valid block ").unwrap();
            assert_eq!(
                stop.split_once(" while importing ").unwrap().0,
                "18 due to invalid block 19"
            );
        }
    }
}

#[test]
fn import_recovers_across_cancun() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path();
    let config = datadir.join("prune.toml");
    fs::write(&config, "[static_files.blocks_per_file]\nstorage_change_sets = 4\n[prune]\nminimum_pruning_distance = 2\n[prune.segments]\nstorage_history = { before = 36 }\n").unwrap();
    let flags = ["--storage.v2=true", "--config", config.to_str().unwrap()];
    write_import_blocks(datadir, 41, |_| {});
    assert_import(datadir, &flags, 41, "41/41 blocks, 143/143 transactions");

    let genesis = Path::new(IMPORT_FIXTURE).join("genesis.json");
    reth_ok(&[
        "prune",
        "--chain",
        genesis.to_str().unwrap(),
        "--datadir",
        datadir.to_str().unwrap(),
        "--config",
        config.to_str().unwrap(),
    ]);
    let files =
        StaticFileProvider::<EthPrimitives>::read_only(datadir.join("static_files")).unwrap();
    assert_eq!(files.get_lowest_range_start(StaticFileSegment::StorageChangeSets), Some(36));
    drop(files);

    // Block 42 activates Cancun. A bad root there must still be detected when 44 also fails.
    write_import_blocks(datadir, 44, |block| {
        if matches!(block.header.number, 42 | 44) {
            block.header.state_root[0] ^= 1;
        }
    });
    assert_import(datadir, &flags, 41, "0/3 blocks, 0/11 transactions");
    write_import_blocks(datadir, 44, |_| {});
    assert_import(datadir, &flags, 44, "3/3 blocks, 11/11 transactions");
}

#[test]
fn import_unwind_resumes_on_node_startup() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path();
    write_import_blocks(datadir, 41, |_| {});
    assert_import(datadir, &[], 41, "41/41 blocks, 143/143 transactions");

    let mut record = None;
    write_import_blocks(datadir, 44, |block| {
        if block.header.number == 44 {
            block.header.state_root[0] ^= 1;
            record = Some(prefix_record(block));
        }
    });
    assert_import(datadir, &["--no-state"], 44, "3/3 blocks, 11/11 transactions");
    let genesis = Path::new(IMPORT_FIXTURE).join("genesis.json");
    let chain = genesis.to_str().unwrap();
    reth_ok(&[
        "stage",
        "run",
        "execution",
        "--chain",
        chain,
        "--datadir",
        datadir.to_str().unwrap(),
        "--from=41",
        "--to=44",
        "--skip-unwind",
        "--commit",
        "--checkpoints",
    ]);

    // Only Execution advanced beyond the verified state at 41. Reopen after the unwind intent
    // was committed, before Execution had a chance to rewind.
    let record = record.unwrap();
    put_import_metadata(datadir, IMPORT_VALID_PREFIX, record.clone());
    let unwind =
        PipelineUnwind { target: 41, stages: vec!["Execution".into()], bad_block: Some(44) };
    put_import_metadata(datadir, PIPELINE_UNWIND, serde_json::to_vec(&unwind).unwrap());
    let node = [
        "node",
        "--chain",
        chain,
        "--datadir",
        datadir.to_str().unwrap(),
        "--disable-discovery",
        "--ipcdisable",
        "--with-unused-ports",
        "--debug.terminate",
    ];

    let limited = Command::new(RETH)
        .env("RUST_LOG", "error")
        .args(node)
        .args(["--debug.max-block=42", "--color=never"])
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&limited.stdout)
            .lines()
            .find_map(|line| line.split_once("backfill sync failed err=").map(|(_, err)| err)),
        Some("pending import prefix at block 43 exceeds node max block 42")
    );
    let db = open_db(datadir.join("db"), DatabaseArguments::test()).unwrap();
    db.view(|tx| {
        assert_eq!(tx.get::<Metadata>(IMPORT_VALID_PREFIX.into()).unwrap(), Some(record));
        assert_eq!(
            tx.get::<StageCheckpoints>("MerkleExecute".into()).unwrap().unwrap().block_number,
            41
        );
    })
    .unwrap();
    drop(db);

    reth_ok(&node);

    let db = open_db(datadir.join("db"), DatabaseArguments::test()).unwrap();
    db.view(|tx| {
        for stage in ["Headers", "Execution", "MerkleExecute", "Finish"] {
            assert_eq!(tx.get::<StageCheckpoints>(stage.into()).unwrap().unwrap().block_number, 43);
        }
        for key in [PIPELINE_UNWIND, IMPORT_VALID_PREFIX] {
            assert_eq!(tx.get::<Metadata>(key.into()).unwrap(), None);
        }
    })
    .unwrap();
    drop(db);

    write_import_blocks(datadir, 44, |_| {});
    assert_import(datadir, &[], 44, "1/1 blocks, 3/3 transactions");
}

#[test]
fn import_pruned_v1_keeps_receipts_in_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path();
    let config = datadir.join("prune.toml");
    fs::write(&config, "[prune.segments]\nreceipts = { distance = 10064 }\n").unwrap();
    let flags = ["--storage.v2=false", "--config", config.to_str().unwrap()];
    write_import_blocks(datadir, 20, |block| {
        if matches!(block.header.number, 18 | 20) {
            block.header.state_root[0] ^= 1;
        }
    });
    assert_import(datadir, &flags, 17, "17/20 blocks, 58/68 transactions");
    let files =
        StaticFileProvider::<EthPrimitives>::read_only(datadir.join("static_files")).unwrap();
    assert_eq!(files.get_highest_static_files().receipts, Some(0));
    assert_eq!(files.get_highest_static_file_tx(StaticFileSegment::Receipts), None);
    drop(files);
    write_import_blocks(datadir, 20, |_| {});
    assert_import(datadir, &flags, 20, "3/3 blocks, 10/10 transactions");
}

#[test]
fn import_retains_pruned_history_for_replay() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path();
    let config = datadir.join("prune.toml");
    fs::write(
        &config,
        "[stages.execution]
max_blocks = 1
[prune.segments]
account_history = { before = 3 }
storage_history = { before = 3 }
",
    )
    .unwrap();
    let flags = ["--config", config.to_str().unwrap()];
    write_import_blocks(datadir, 3, |block| {
        if block.header.number == 3 {
            block.header.gas_used += 1;
        }
    });
    assert_import(datadir, &flags, 2, "2/3 blocks, 8/11 transactions");

    write_import_blocks(datadir, 3, |_| {});
    assert_import(datadir, &flags, 3, "1/1 blocks, 3/3 transactions");
}

#[test]
fn import_strict_reports_replay_error() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path();
    let mut record = None;
    let mut expected = String::new();
    write_import_blocks(datadir, 20, |block| {
        if block.header.number == 19 {
            let root = block.header.state_root;
            block.header.state_root[0] ^= 1;
            expected = format!("Error: stage encountered an error in block #19: validation error: mismatched block state root: got {root}, expected {}", block.header.state_root);
        }
        if block.header.number == 20 {
            record = Some(prefix_record(block));
        }
    });
    assert_import(datadir, &["--no-state"], 20, "20/20 blocks, 68/68 transactions");
    put_import_metadata(datadir, IMPORT_VALID_PREFIX, record.unwrap());
    fs::write(datadir.join("blocks.rlp"), []).unwrap();
    assert_eq!(
        failed_import(datadir, "--fail-on-invalid-block").lines().next(),
        Some(expected.as_str())
    );
    assert_import(datadir, &["--fail-on-invalid-block"], 18, "0/0 blocks, 0/0 transactions");
}

fn failed_import(datadir: &Path, flag: &str) -> String {
    let output = Command::new(RETH)
        .args(["import", "--color=never", "--chain"])
        .arg(Path::new(IMPORT_FIXTURE).join("genesis.json"))
        .arg("--datadir")
        .arg(datadir)
        .arg(flag)
        .arg(datadir.join("blocks.rlp"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    String::from_utf8(output.stderr).unwrap()
}

#[test]
fn import_era_help() {
    let stdout = reth_ok(&["import-era", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
}

#[test]
fn export_era_help() {
    let stdout = reth_ok(&["export-era", "--help"]);
    assert!(stdout.contains("--chain"), "stdout: {stdout}");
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

#[tokio::test]
async fn dev_node_send_tx_and_mine() {
    let (reth, _datadir) = spawn_dev();
    let provider = ProviderBuilder::new().connect_http(reth.endpoint().parse().unwrap());

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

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
