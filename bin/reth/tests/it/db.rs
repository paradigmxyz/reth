use super::*;
use alloy_primitives::{Address, B256, U256};
use reth_chainspec::DEV;
use reth_db::{
    init_db,
    mdbx::DatabaseArguments,
    open_db,
    tables::{HeaderNumbers, PackedAccountsTrie, PackedStoragesTrie, PlainStorageState},
    transaction::DbTxMut,
    Database, RawDupSort, RawTable, RawValue,
};
use reth_primitives_traits::StorageEntry;
use serde_json::{json, Value};
use std::io::Write;

fn db_get_mdbx(datadir: &str, table: &str, key: &str, args: &[&str]) -> String {
    let mut cmd = vec!["db", "--chain", "dev", "--datadir", datadir, "get", "mdbx", table, key];
    cmd.extend_from_slice(args);
    reth_ok(&cmd)
}

#[test]
fn db_get_mdbx_subkey_points_and_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();

    let address = Address::with_last_byte(0xaa);
    let next_address = Address::with_last_byte(0xcc);
    let next_entry = StorageEntry::new(B256::ZERO, U256::ONE);
    let stored = B256::with_last_byte(3);
    // Include a leading zero in the stored integer to distinguish raw output from re-encoding.
    let raw = [stored.as_slice(), &[0, 0x21]].concat();
    init_db(dir.path().join("db"), DatabaseArguments::test())
        .unwrap()
        .update(|tx| {
            tx.put::<PlainStorageState>(
                address,
                StorageEntry::new(B256::with_last_byte(1), U256::from(11)),
            )?;
            tx.put::<RawDupSort<PlainStorageState>>(address.into(), RawValue::from_vec(raw))?;
            tx.put::<PlainStorageState>(next_address, next_entry)
        })
        .unwrap()
        .unwrap();

    let key = address.to_string();
    let get = |args: &[&str]| db_get_mdbx(datadir, "PlainStorageState", &key, args);

    let gap = B256::with_last_byte(2).to_string();
    let end = B256::with_last_byte(4).to_string();
    assert_eq!(get(&[&gap]), "");
    assert_eq!(get(&[&end]), "");

    let present = stored.to_string();
    let entry = json!({ "key": stored, "value": "0x21" });
    assert_eq!(serde_json::from_str::<Value>(&get(&[&present])).unwrap(), entry);
    assert_eq!(get(&[&present, "--raw"]), format!("{present}0021\n"));
    assert_eq!(get(&[&gap, &key, &present, "--raw"]), "");
    assert_eq!(
        serde_json::from_str::<Value>(&get(&[&present, &key, &end, "--raw"])).unwrap(),
        json!({ "key": address, "val": format!("{present}0021") })
    );

    let range = get(&[&gap, &key, &end]);
    assert_eq!(
        serde_json::from_str::<Value>(&range).unwrap(),
        json!({ "key": address, "val": entry })
    );

    let upper = Address::with_last_byte(0xdd).to_string();
    let range_from = |start: Address| {
        db_get_mdbx(datadir, "PlainStorageState", &start.to_string(), &[&end, &upper])
    };
    // Both an exhausted address and a missing address start at the next account's first slot.
    for start in [address, Address::with_last_byte(0xbb)] {
        assert_eq!(
            serde_json::from_str::<Value>(&range_from(start)).unwrap(),
            json!({ "key": next_address, "val": next_entry })
        );
    }
    assert_eq!(range_from(next_address), "");
}

#[test]
fn db_get_mdbx_packed_trie_keys() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    reth_ok(&["init", "--chain", "dev", "--datadir", datadir, "--storage.v2=true"]);

    let key = B256::with_last_byte(1);
    let entry = json!({
        "nibbles": "0xa0",
        "node": { "state_mask": 3, "tree_mask": 0, "hash_mask": 0, "hashes": [], "root_hash": null }
    });
    open_db(dir.path().join("db"), DatabaseArguments::test())
        .unwrap()
        .update(|tx| {
            tx.put::<PackedAccountsTrie>(
                serde_json::from_value(entry["nibbles"].clone()).unwrap(),
                serde_json::from_value(entry["node"].clone()).unwrap(),
            )?;
            tx.put::<PackedStoragesTrie>(key, serde_json::from_value(entry.clone()).unwrap())
        })
        .unwrap()
        .unwrap();

    let account = |args: &[&str]| db_get_mdbx(datadir, "AccountsTrie", "0xa0", args);
    assert_eq!(serde_json::from_str::<Value>(&account(&[])).unwrap(), entry["node"]);
    assert_eq!(
        serde_json::from_str::<Value>(&account(&["0xb"])).unwrap(),
        json!({ "key": "0xa0", "val": entry["node"] })
    );

    let key = key.to_string();
    let get = |args: &[&str]| db_get_mdbx(datadir, "StoragesTrie", &key, args);
    assert_eq!(serde_json::from_str::<Value>(&get(&["0xa0"])).unwrap(), entry);
    // The packed paths for 0xa and 0xa0 differ only in the encoded nibble count.
    assert_eq!(get(&["0xa", "--raw"]), "");
    let range = get(&["0xa", &key, "0xb"]);
    assert_eq!(serde_json::from_str::<Value>(&range).unwrap(), json!({ "key": key, "val": entry }));
}

#[test]
fn db_get_mdbx_raw_table_range() {
    let dir = tempfile::tempdir().unwrap();
    let key = B256::with_last_byte(1);
    // The block number decoder accepts trailing bytes that re-encoding would drop.
    let raw = [33u64.to_le_bytes().as_slice(), &[0xff]].concat();
    init_db(dir.path().join("db"), DatabaseArguments::test())
        .unwrap()
        .update(|tx| tx.put::<RawTable<HeaderNumbers>>(key.into(), RawValue::from_vec(raw)))
        .unwrap()
        .unwrap();

    let range = db_get_mdbx(
        dir.path().to_str().unwrap(),
        "HeaderNumbers",
        &key.to_string(),
        &[&B256::with_last_byte(2).to_string(), "--raw"],
    );
    assert_eq!(
        serde_json::from_str::<Value>(&range).unwrap(),
        json!({ "key": key, "val": "0x2100000000000000ff" })
    );
}

#[test]
fn db_drop_clears_rocksdb_history() {
    let node = tempfile::tempdir().unwrap();
    let rocks = tempfile::tempdir().unwrap();
    let paths = [
        "--datadir",
        node.path().to_str().unwrap(),
        "--datadir.rocksdb",
        rocks.path().to_str().unwrap(),
    ];
    let run = |cmd: &str, chain: &str, args: &[&str]| {
        reth_ok(&[&[cmd, "--chain", chain], paths.as_slice(), args].concat())
    };
    let account = Address::ZERO.to_string();
    let genesis = json!({
        "config": { "chainId": DEV.chain.id() },
        "alloc": { (&account): { "balance": "0x1" } }
    })
    .to_string();
    let history = ["get", "rocksdb", "accounts-history", &account];

    run("init", &genesis, &["--storage.v2=true"]);
    assert_eq!(serde_json::from_str::<Vec<u64>>(&run("db", &genesis, &history)).unwrap(), [0]);
    run("db", &genesis, &["drop", "--force"]);
    run("init", "dev", &["--storage.v2=true"]);
    assert_eq!(run("db", "dev", &history), "");
}

#[test]
fn db_list_trie_rows_across_storage_layouts() {
    let dirs = ["--storage.v2=false", "--storage.v2=true"].map(|layout| {
        let dir = tempfile::tempdir().unwrap();
        reth_ok(&["init", "--chain", "hoodi", "--datadir", dir.path().to_str().unwrap(), layout]);
        dir
    });

    for table in ["StoragesTrie", "AccountsTrie"] {
        let [legacy, packed] = dirs.each_ref().map(|dir| {
            let datadir = dir.path().to_str().unwrap();
            let rows =
                reth_ok(&["db", "--chain", "hoodi", "--datadir", datadir, "list", table, "--json"]);
            serde_json::from_str::<Vec<Value>>(&rows).unwrap()
        });
        assert!(!legacy.is_empty(), "{table}");
        assert_eq!(packed, legacy, "{table}");
    }
}

#[test]
fn db_list_raw_returns_stored_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    let address = Address::with_last_byte(1);
    let slot = B256::with_last_byte(2);
    // A leading zero survives in MDBX but is removed when the value is re-encoded.
    let raw = [slot.as_slice(), &[0, 0x21]].concat();
    init_db(dir.path().join("db"), DatabaseArguments::test())
        .unwrap()
        .update(|tx| {
            tx.put::<RawDupSort<PlainStorageState>>(address.into(), RawValue::from_vec(raw.clone()))
        })
        .unwrap()
        .unwrap();

    let args =
        ["db", "--chain", "dev", "--datadir", datadir, "list", "PlainStorageState", "--json"];
    let rows = reth_ok(&[args.as_slice(), &["--raw"]].concat());
    assert_eq!(serde_json::from_str::<Value>(&rows).unwrap(), json!([[address, raw]]));

    let rows = reth_ok(&args);
    let decoded = StorageEntry::new(slot, U256::from(0x21));
    assert_eq!(serde_json::from_str::<Value>(&rows).unwrap(), json!([[address, decoded]]));
}

#[test]
fn db_get_static_file_storage_changesets_by_address() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    let first = Address::ZERO;
    let second = Address::with_last_byte(2);
    let genesis = json!({
        "config": { "chainId": DEV.chain.id() },
        "alloc": {
            (first.to_string()): { "balance": "0x0", "storage": { "0x00": "0x01", "0x01": "0x02", "0x02": "0x03" } },
            (second.to_string()): { "balance": "0x0", "storage": { "0x00": "0x04" } }
        }
    })
    .to_string();
    let run = |cmd, args: &[&str]| {
        reth_ok(&[&[cmd, "--chain", &genesis, "--datadir", datadir], args].concat())
    };
    run("init", &["--storage.v2=true"]);

    let get = |address| {
        let key = json!([0, address]).to_string();
        let rows = run("db", &["get", "static-file", "storage-change-sets", &key]);
        serde_json::from_str::<Value>(&rows).unwrap()
    };
    let row = |address, slot| {
        json!([[0, address], StorageEntry::new(B256::with_last_byte(slot), U256::ZERO)])
    };
    assert_eq!(get(first), json!([row(first, 0), row(first, 1), row(first, 2)]));
    assert_eq!(get(second), json!([row(second, 0)]));
    assert_eq!(get(Address::with_last_byte(3)), json!([]));
}

#[test]
fn db_checkpoints_and_settings_before_static_file_repair() {
    for storage_v2 in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let datadir = dir.path().to_str().unwrap();
        let run = |cmd, args: &[&str]| {
            reth_ok(&[&[cmd, "--chain", "dev", "--datadir", datadir], args].concat())
        };
        run(
            "init",
            &[&format!("--storage.v2={storage_v2}"), "--static-files.blocks-per-file.headers=100"],
        );
        run(
            "db",
            &[
                "prune-checkpoints",
                "set",
                "--segment",
                "receipts",
                "--block-number",
                "0",
                "--mode",
                "full",
            ],
        );

        // Model an interrupted append: the header data extends beyond the last committed offset.
        let path = dir.path().join("static_files/static_file_headers_0_99");
        fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(&[0]).unwrap();
        let len = fs::metadata(&path).unwrap().len();
        assert_eq!(
            run("db", &["stage-checkpoints", "get", "--stage", "execution"]).trim_end(),
            "Execution: Some(StageCheckpoint { block_number: 0, stage_checkpoint: None })"
        );
        assert_eq!(
            run("db", &["prune-checkpoints", "get", "--segment", "receipts"]),
            "  Segment:      Receipts\n  Block Number: 0\n  Tx Number:    -\n  Prune Mode:   Full\n"
        );
        assert_eq!(
            run("db", &["settings", "get"]),
            format!("Current storage settings:\nStorageSettings {{\n    storage_v2: {storage_v2},\n}}\n")
        );
        assert_eq!(fs::metadata(path).unwrap().len(), len);
    }
}

#[test]
fn db_list_empty_page() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    reth_ok(&["init", "--chain", "dev", "--datadir", datadir, "--storage.v2=false"]);
    let args = ["db", "--chain", "dev", "--datadir", datadir, "list", "HeaderNumbers", "--skip"];
    let list = |skip, mode| reth_ok(&[args.as_slice(), &[skip, mode]].concat());
    assert_eq!(list("0", "--count"), "1 entries found.\n");
    for skip in ["1", "2"] {
        assert_eq!(list(skip, "--json"), "[]\n");
        assert_eq!(list(skip, "--count"), "0 entries found.\n");
    }

    let invalid =
        Command::new(RETH).args(args).args(["1", "--json", "--search", "0xzz"]).output().unwrap();
    assert_eq!(invalid.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&invalid.stderr).lines().find(|line| line.starts_with("Error:")),
        Some("Error: Invalid hex content after 0x prefix in --search (expected valid hex like 0xdeadbeef).")
    );
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn db_list_restores_terminal_on_broken_pipe() {
    let dir = tempfile::tempdir().unwrap();
    let datadir = dir.path().to_str().unwrap();
    reth_ok(&["init", "--chain", "dev", "--datadir", datadir]);

    // Break the pipe during setup, then after the first frame hides the cursor.
    let probe = r#"
        stty echo icanon isig rows 24 cols 80 || exit 2
        restored() {
            test "$(stty -a | tr ' ;' '\n' | grep -Ecx 'echo|icanon|isig')" = 3
        }
        "$RETH" db --chain dev --datadir "$DB" list HeaderNumbers | true
        restored || exit 2

        # Close both output streams as soon as the terminal sends ESC[?25l.
        "$RETH" db --chain dev --datadir "$DB" list HeaderNumbers 2>&1 | (
            while IFS= read -r -t 10 -d l seq; do
                case "$seq" in *'[?25') exit 0 ;; esac
            done
            exit 1
        ) || exit 3
        restored
    "#;
    let mut script = Command::new("script");
    #[cfg(target_os = "linux")]
    script.env("SHELL", "/bin/bash").args(["-qec", probe, "/dev/null"]);
    #[cfg(target_os = "macos")]
    script.args(["-q", "/dev/null", "bash", "-c", probe]);
    let output = script
        .env("RUST_BACKTRACE", "0")
        .env("RETH", RETH)
        .env("DB", datadir)
        .env("RUST_LOG", "off")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("Broken pipe (os error 32)"),
        "{output:?}"
    );
}
