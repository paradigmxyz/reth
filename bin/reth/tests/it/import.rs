//! File import and interrupted-prefix recovery through the CLI.

use super::*;
use reth_db::{
    mdbx::DatabaseArguments,
    open_db,
    tables::{Metadata, Receipts, StageCheckpoints},
    transaction::{DbTx, DbTxMut},
    Database, DatabaseEnv,
};
use reth_ethereum_primitives::EthPrimitives;
use reth_provider::{
    metadata::{
        keys::{IMPORT_VALID_PREFIX, PIPELINE_UNWIND},
        ImportRecovery,
    },
    providers::StaticFileProvider,
    PipelineUnwind, StaticFileSegment,
};

fn write_import_blocks(
    datadir: &Path,
    count: usize,
    mut edit: impl FnMut(&mut Block),
) -> Vec<Block> {
    let blocks = fs::read(Path::new(GENESIS).with_file_name("chain.rlp")).unwrap();
    let mut remaining = blocks.as_slice();
    let mut encoded = Vec::new();
    let mut chain = Vec::<Block>::with_capacity(count);
    for _ in 0..count {
        let mut block = Block::decode_sealed(&mut remaining).unwrap().into_inner();
        if let Some(parent) = chain.last() {
            block.header.parent_hash = parent.header.hash_slow();
        }
        edit(&mut block);
        Block::rlp_encode_from_parts(&block.header, &block.body, &mut encoded);
        chain.push(block);
    }
    fs::write(datadir.join("blocks.rlp"), encoded).unwrap();
    chain
}

fn command_args<'a>(datadir: &'a Path, command: &[&'a str], flags: &[&'a str]) -> Vec<&'a str> {
    let mut args = command.to_vec();
    args.extend(["--chain", GENESIS, "--datadir", datadir.to_str().unwrap(), "--color=never"]);
    args.extend_from_slice(flags);
    args
}

fn import_args<'a>(datadir: &'a Path, flags: &[&'a str], input: &'a Path) -> Vec<&'a str> {
    let mut args = command_args(datadir, &["import"], flags);
    args.extend(["--log.stdout.filter=reth::cli=info", input.to_str().unwrap()]);
    args
}

fn assert_import(datadir: &Path, flags: &[&str], height: u64, counts: &str) -> String {
    let stdout = reth_ok(&import_args(datadir, flags, &datadir.join("blocks.rlp")));
    assert_eq!(stdout.trim_end().rsplit_once("Import complete. Total: ").unwrap().1, counts);

    assert_import_checkpoints(datadir, height, flags.contains(&"--no-state"));
    stdout
}

fn database(datadir: &Path) -> DatabaseEnv {
    open_db(datadir.join("db"), DatabaseArguments::test()).unwrap()
}

fn checkpoint_height(tx: &impl DbTx, stage: &str) -> Option<u64> {
    tx.get::<StageCheckpoints>(stage.into()).unwrap().map(|checkpoint| checkpoint.block_number)
}

fn assert_import_checkpoints(datadir: &Path, height: u64, no_state: bool) {
    let db = database(datadir);
    let tx = db.tx().unwrap();
    for stage in ["Headers", "Bodies", "Finish"] {
        assert_eq!(checkpoint_height(&tx, stage), Some(height), "{stage}");
    }
    if !no_state {
        for stage in ["Execution", "MerkleExecute", "IndexAccountHistory", "IndexStorageHistory"] {
            assert_eq!(checkpoint_height(&tx, stage), Some(height), "{stage}");
        }
    }
    for key in [PIPELINE_UNWIND, IMPORT_VALID_PREFIX] {
        assert_eq!(tx.get::<Metadata>(key.to_owned()).unwrap(), None);
    }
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
    serde_json::to_vec(&ImportRecovery {
        parent: (block.header.number - 1, block.header.parent_hash).into(),
        rejected: block.header.hash_slow(),
        no_state: false,
        retained_history: None,
        replay_error: None,
    })
    .unwrap()
}

fn put_import_metadata(datadir: &Path, key: &str, bytes: Vec<u8>) {
    database(datadir).update(|tx| tx.put::<Metadata>(key.to_owned(), bytes)).unwrap().unwrap();
}

fn assert_bad_root_prefix(datadir: &Path, flags: &[&str], first_bad: u64, counts: &str) {
    write_import_blocks(datadir, 20, |block| {
        if block.header.number == first_bad || block.header.number == 20 {
            block.header.state_root[0] ^= 1;
        }
    });
    assert_import(datadir, flags, first_bad - 1, counts);
}

#[test]
fn import_retains_valid_prefix_on_bad_roots() {
    for (first_bad, counts) in
        [(18, "17/20 blocks, 58/68 transactions"), (19, "18/20 blocks, 61/68 transactions")]
    {
        let dir = tempfile::tempdir().unwrap();
        assert_bad_root_prefix(dir.path(), &[], first_bad, counts);
    }
}

#[test]
fn import_resumes_with_execution_behind() {
    for bad in [20, 19] {
        let dir = tempfile::tempdir().unwrap();
        let datadir = dir.path();
        let chain = write_import_blocks(datadir, 21, |block| {
            if block.header.number >= bad {
                block.header.state_root[0] ^= 1;
            }
        });
        assert_import(datadir, &["--no-state"], 21, "21/21 blocks, 71/71 transactions");

        put_import_metadata(datadir, IMPORT_VALID_PREFIX, prefix_record(&chain[19]));
        let blocks = datadir.join("blocks.rlp");
        if bad == 20 {
            // State rewound to genesis, generic unwind record cleared, replay not yet started.
            let db = database(datadir);
            assert_eq!(db.view(|tx| checkpoint_height(tx, "Execution")).unwrap(), Some(0));
            drop(db);
            fs::write(blocks, []).unwrap();
            assert_import(datadir, &[], 19, "0/0 blocks, 0/0 transactions");
        } else {
            // Recovery rejects block 19 before decoding the replacement chain or opening file two.
            fs::remove_file(blocks).unwrap();
            let replacement = Path::new(GENESIS).with_file_name("chain.rlp");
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

    reth_ok(&command_args(datadir, &["prune"], &["--config", config.to_str().unwrap()]));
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

    let chain = write_import_blocks(datadir, 44, |block| {
        if block.header.number == 44 {
            block.header.state_root[0] ^= 1;
        }
    });
    assert_import(datadir, &["--no-state"], 44, "3/3 blocks, 11/11 transactions");
    reth_ok(&command_args(
        datadir,
        &["stage", "run", "execution"],
        &["--from=41", "--to=44", "--skip-unwind", "--commit", "--checkpoints"],
    ));

    // Only Execution advanced beyond the verified state at 41. Reopen after the unwind intent
    // was committed, before Execution had a chance to rewind.
    let record = prefix_record(&chain[43]);
    put_import_metadata(datadir, IMPORT_VALID_PREFIX, record.clone());
    let unwind =
        PipelineUnwind { target: 41, stages: vec!["Execution".into()], bad_block: Some(44) };
    put_import_metadata(datadir, PIPELINE_UNWIND, serde_json::to_vec(&unwind).unwrap());
    let node = command_args(
        datadir,
        &["node"],
        &["--disable-discovery", "--ipcdisable", "--with-unused-ports", "--debug.terminate"],
    );
    let limited = Command::new(RETH)
        .env("RUST_LOG", "error")
        .args(&node)
        .arg("--debug.max-block=42")
        .output()
        .unwrap();
    assert_eq!(limited.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&limited.stdout)
            .lines()
            .find_map(|line| line.split_once("backfill sync failed err=").map(|(_, err)| err)),
        Some("pending import prefix at block 43 exceeds node max block 42")
    );
    let db = database(datadir);
    db.view(|tx| {
        assert_eq!(tx.get::<Metadata>(IMPORT_VALID_PREFIX.into()).unwrap(), Some(record));
        assert_eq!(checkpoint_height(tx, "MerkleExecute"), Some(41));
    })
    .unwrap();
    drop(db);

    reth_ok(&node);

    assert_import_checkpoints(datadir, 43, false);

    write_import_blocks(datadir, 44, |_| {});
    assert_import(datadir, &[], 44, "1/1 blocks, 3/3 transactions");
}

#[test]
fn import_pruned_v1_keeps_receipts_in_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path();
    let config = datadir.join("prune.toml");
    fs::write(
        &config,
        "[stages.execution]\nmax_blocks = 1\n[prune]\nminimum_pruning_distance = 17\n[prune.segments]\nreceipts = { distance = 17 }\n",
    )
    .unwrap();
    let flags = ["--storage.v2=false", "--config", config.to_str().unwrap()];
    assert_bad_root_prefix(datadir, &flags, 18, "17/20 blocks, 58/68 transactions");
    let files =
        StaticFileProvider::<EthPrimitives>::read_only(datadir.join("static_files")).unwrap();
    assert_eq!(files.get_highest_static_files().receipts, Some(0));
    assert_eq!(files.get_highest_static_file_tx(StaticFileSegment::Receipts), None);
    drop(files);
    let db = database(datadir);
    assert_eq!(db.view(|tx| tx.entries::<Receipts>().unwrap()).unwrap(), 58);
    drop(db);
    write_import_blocks(datadir, 20, |_| {});
    assert_import(datadir, &flags, 20, "3/3 blocks, 10/10 transactions");

    // With just one execution commit ahead of Merkle, replay must still restore its receipts.
    let single = tempfile::tempdir().unwrap();
    write_import_blocks(single.path(), 20, |block| {
        if block.header.number == 2 {
            block.header.gas_used += 1;
        }
    });
    assert_import(single.path(), &flags, 1, "1/20 blocks, 4/68 transactions");
    assert_eq!(database(single.path()).view(|tx| tx.entries::<Receipts>().unwrap()).unwrap(), 4);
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
    let mut reason = String::new();
    let chain = write_import_blocks(datadir, 20, |block| {
        if block.header.number == 19 {
            let root = block.header.state_root;
            block.header.state_root[0] ^= 1;
            reason = format!(
                "validation error: mismatched block state root: got {root}, expected {}",
                block.header.state_root
            );
        }
    });
    assert_import(datadir, &["--no-state"], 20, "20/20 blocks, 68/68 transactions");
    fs::write(datadir.join("blocks.rlp"), []).unwrap();
    let original = prefix_record(&chain[19]);
    let set_pruned_height = |height| {
        reth_ok(&command_args(
            datadir,
            &["db"],
            &["prune-checkpoints", "set", "--segment=account-history", "--mode=full", height],
        ));
    };
    let strict_error = || {
        let output = Command::new(RETH)
            .args(import_args(datadir, &["--fail-on-invalid-block"], &datadir.join("blocks.rlp")))
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        String::from_utf8(output.stderr).unwrap().lines().next().unwrap().to_owned()
    };

    // Interrupt finalization with the pruning guard so we can capture the real durable record.
    set_pruned_height("--block-number=19");
    put_import_metadata(datadir, IMPORT_VALID_PREFIX, original.clone());
    assert_eq!(
        strict_error(),
        "Error: Cannot unwind to block 18 as AccountHistory is pruned through block 19"
    );
    let narrowed = database(datadir)
        .view(|tx| tx.get::<Metadata>(IMPORT_VALID_PREFIX.into()).unwrap().unwrap())
        .unwrap();
    set_pruned_height("--block-number=0");

    // Reject during live replay, then retry after that rewind removed the original candidate.
    for record in [original, narrowed] {
        put_import_metadata(datadir, IMPORT_VALID_PREFIX, record);
        assert_eq!(
            strict_error(),
            format!("Error: stage encountered an error in block #19: {reason}")
        );
    }
    assert_import(datadir, &["--fail-on-invalid-block"], 18, "0/0 blocks, 0/0 transactions");
}
