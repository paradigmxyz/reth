mod extras {
    use super::*;
    use reth_concurrency::sync::{mpsc, thread};
    use reth_db::{
        table::TableImporter,
        tables::{RawDupSort, RawKey, RawTable, RawValue},
    };
    use std::sync::Arc;

    type ByteRows = Vec<(Vec<u8>, Vec<u8>)>;

    #[derive(Debug, PartialEq, Eq)]
    struct ByteSnapshot {
        ordinary: ByteRows,
        duplicates: ByteRows,
        ordinary_entries: usize,
        duplicate_entries: usize,
    }

    fn byte_dump<TX: DbTx>(tx: &TX) -> Result<ByteSnapshot, DatabaseError> {
        let ordinary = tx
            .cursor_read::<RawTable<Ordinary>>()?
            .walk(None)?
            .map(|row| row.map(|(key, value)| (key.into_key(), value.into_value())))
            .collect::<Result<ByteRows, _>>()?;
        let duplicates = tx
            .cursor_dup_read::<RawDupSort<Duplicates>>()?
            .walk(None)?
            .map(|row| row.map(|(key, value)| (key.into_key(), value.into_value())))
            .collect::<Result<ByteRows, _>>()?;
        let ordinary_entries = tx.entries::<RawTable<Ordinary>>()?;
        let duplicate_entries = tx.entries::<RawDupSort<Duplicates>>()?;
        assert_eq!(ordinary.len(), ordinary_entries);
        assert_eq!(duplicates.len(), duplicate_entries);
        Ok(ByteSnapshot { ordinary, duplicates, ordinary_entries, duplicate_entries })
    }

    fn boundary_bytes(path: &Path, report: &mut Report) -> Fallible<()> {
        let real_path = path.join("mdbx");
        let stub_path = path.join("stub");
        let real = create_real(&real_path)?;
        let stub = create_stub(&stub_path)?;
        let rsnapshot = real.tx()?;
        let ssnapshot = stub.tx()?;
        let before = byte_dump(&rsnapshot)?;
        let rtx = real.tx_mut()?;
        let stx = stub.tx_mut()?;
        macro_rules! compare {
            ($r:expr, $s:expr, $label:expr) => {{
                fs::write(path.join("last-operation.txt"), format!("{}\n", $label))?;
                let r = $r.map_err(failure);
                let s = $s.map_err(failure);
                assert_eq!(r, s, "byte boundary operation: {}", $label);
                assert_eq!(
                    byte_dump(&rtx)?,
                    byte_dump(&stx)?,
                    "byte boundary table dump: {}",
                    $label
                );
                assert_eq!(byte_dump(&rsnapshot)?, before, "native byte snapshot isolation");
                assert_eq!(byte_dump(&ssnapshot)?, before, "stub byte snapshot isolation");
                report.journal.push(format!("bytes:{}:{r:?}", $label));
                count(
                    &mut report.counters,
                    if r.is_ok() { "byte_boundary.success" } else { "byte_boundary.typed_error" },
                );
                count(&mut report.counters, "byte_boundary.full_dump_checks");
            }};
        }
        // Probe around both 4 KiB-page limits, but use the native result as the oracle.
        for key_len in [0, 1, 31, 32, 255, 1979, 1980, 1981, 2021, 2022, 2023, 4096] {
            for value_len in [0, 1, 2, 31, 32, 255, 1979, 1980, 1981, 2021, 2022, 2023, 4096, 8192]
            {
                let key = vec![42; key_len];
                let mut value = vec![7; value_len];
                if let Some(last) = value.last_mut() {
                    *last = 9;
                }
                let label = format!("put key_bytes={key_len} value_bytes={value_len}");
                compare!(
                    rtx.put::<RawTable<Ordinary>>(
                        RawKey::from_vec(key.clone()),
                        RawValue::from_vec(value.clone())
                    ),
                    stx.put::<RawTable<Ordinary>>(
                        RawKey::from_vec(key.clone()),
                        RawValue::from_vec(value.clone())
                    ),
                    format!("ordinary {label}")
                );
                compare!(
                    rtx.put::<RawDupSort<Duplicates>>(
                        RawKey::from_vec(key.clone()),
                        RawValue::from_vec(value.clone())
                    ),
                    stx.put::<RawDupSort<Duplicates>>(
                        RawKey::from_vec(key.clone()),
                        RawValue::from_vec(value.clone())
                    ),
                    format!("duplicates {label}")
                );
                compare!(
                    rtx.get::<RawTable<Ordinary>>(RawKey::from_vec(key.clone())),
                    stx.get::<RawTable<Ordinary>>(RawKey::from_vec(key.clone())),
                    format!("ordinary get key_bytes={key_len}")
                );
                compare!(
                    rtx.get_by_encoded_key::<RawDupSort<Duplicates>>(&key),
                    stx.get_by_encoded_key::<RawDupSort<Duplicates>>(&key),
                    format!("duplicates get_encoded key_bytes={key_len}")
                );
            }
        }
        // Adjacent keys differ only after a long shared prefix; values share prefixes too.
        compare!(rtx.clear::<Ordinary>(), stx.clear::<Ordinary>(), "ordinary clear");
        compare!(rtx.clear::<Duplicates>(), stx.clear::<Duplicates>(), "duplicates clear");
        let mut rc = rtx.cursor_write::<RawTable<Ordinary>>()?;
        let mut sc = stx.cursor_write::<RawTable<Ordinary>>()?;
        let mut rd = rtx.cursor_dup_write::<RawDupSort<Duplicates>>()?;
        let mut sd = stx.cursor_dup_write::<RawDupSort<Duplicates>>()?;
        for suffix in [0, 1, 255] {
            let mut key = vec![42; 1979];
            key.push(suffix);
            for value_len in [0, 1, 31, 32, 1000, 1980, 2022, 2023] {
                let mut bytes = vec![7; value_len];
                if let Some(last) = bytes.last_mut() {
                    *last = suffix;
                }
                let val = RawValue::from_vec(bytes.clone());
                compare!(
                    rc.upsert(RawKey::from_vec(key.clone()), &val),
                    sc.upsert(RawKey::from_vec(key.clone()), &val),
                    format!("ordinary cursor upsert long-prefix suffix={suffix} bytes={value_len}")
                );
                compare!(
                    rd.upsert(RawKey::from_vec(key.clone()), &val),
                    sd.upsert(RawKey::from_vec(key.clone()), &val),
                    format!(
                        "duplicate cursor upsert long-prefix suffix={suffix} bytes={value_len}"
                    )
                );
                compare!(
                    rd.seek_by_key_subkey(RawKey::from_vec(key.clone()), RawKey::from_vec(vec![7])),
                    sd.seek_by_key_subkey(RawKey::from_vec(key.clone()), RawKey::from_vec(vec![7])),
                    format!("duplicate byte-prefix seek suffix={suffix} bytes={value_len}")
                );
            }
        }
        drop((rc, sc, rd, sd));
        assert_eq!(rtx.commit_durable().map_err(failure), stx.commit_durable().map_err(failure));
        assert_eq!(byte_dump(&real.tx()?)?, byte_dump(&stub.tx()?)?, "committed byte tables");
        report.snapshots.push(fs::read(stub_path.join("reth-dst-db.snapshot"))?);
        drop((rsnapshot, ssnapshot, real, stub));
        let real = create_real(&real_path)?;
        let stub = create_stub(&stub_path)?;
        assert_eq!(
            byte_dump(&real.tx()?)?,
            byte_dump(&stub.tx()?)?,
            "reopened variable-length values"
        );
        count(&mut report.counters, "byte_boundary.reopen_checks");
        Ok(())
    }

    fn importers(path: &Path, report: &mut Report) -> Fallible<()> {
        let real = create_real(&path.join("mdbx"))?;
        let stub = create_stub(&path.join("stub"))?;
        let rtx = real.tx_mut()?;
        let stx = stub.tx_mut()?;
        for key in [1, 3, 5] {
            assert_eq!(
                rtx.put::<Ordinary>(vec![key], value(key, 1)).map_err(failure),
                stx.put::<Ordinary>(vec![key], value(key, 1)).map_err(failure)
            );
            assert_eq!(dump(&rtx)?, dump(&stx)?);
            for suffix in [1, 2, 3] {
                assert_eq!(
                    rtx.put::<Duplicates>(vec![key], value(1, suffix)).map_err(failure),
                    stx.put::<Duplicates>(vec![key], value(1, suffix)).map_err(failure)
                );
                assert_eq!(dump(&rtx)?, dump(&stx)?);
            }
        }
        assert_eq!(rtx.commit_durable().map_err(failure), stx.commit_durable().map_err(failure));
        let real_source = real.tx()?;
        let ssource = stub.tx()?;
        let source = dump(&real_source)?;
        assert_eq!(source, dump(&ssource)?);
        // Source readers remain pinned while destinations in the same environments are cleared.
        for scenario in 0..10 {
            let rtx = real.tx_mut()?;
            let stx = stub.tx_mut()?;
            macro_rules! compare {
                ($r:expr, $s:expr, $label:expr) => {{
                    fs::write(path.join("last-operation.txt"), format!("{}\n", $label))?;
                    let r = $r.map_err(failure);
                    let s = $s.map_err(failure);
                    assert_eq!(r, s, "importer scenario={scenario} {}", $label);
                    assert_eq!(
                        dump(&rtx)?,
                        dump(&stx)?,
                        "importer dump scenario={scenario} {}",
                        $label
                    );
                    assert_eq!(dump(&real_source)?, source);
                    assert_eq!(dump(&ssource)?, source);
                    report.journal.push(format!("import:{scenario}:{}:{r:?}", $label));
                    count(
                        &mut report.counters,
                        format!(
                            "importer.{}.{}",
                            $label,
                            if r.is_ok() { "success" } else { "typed_error" }
                        ),
                    );
                }};
            }
            compare!(rtx.clear::<Ordinary>(), stx.clear::<Ordinary>(), "clear_ordinary");
            compare!(rtx.clear::<Duplicates>(), stx.clear::<Duplicates>(), "clear_duplicates");
            match scenario {
                0 => compare!(
                    rtx.import_table::<Ordinary, _>(&real_source),
                    stx.import_table::<Ordinary, _>(&ssource),
                    "table_ordinary"
                ),
                1 => compare!(
                    rtx.import_table::<Duplicates, _>(&real_source),
                    stx.import_table::<Duplicates, _>(&ssource),
                    "table_duplicates"
                ),
                2 => compare!(
                    rtx.import_dupsort::<Duplicates, _>(&real_source),
                    stx.import_dupsort::<Duplicates, _>(&ssource),
                    "dupsort"
                ),
                3..=8 => {
                    let (from, to) = match scenario {
                        3 => (None, vec![3]),
                        4 => (Some(vec![2]), vec![4]),
                        5 => (Some(vec![3]), vec![3]),
                        6 => (Some(vec![5]), vec![1]),
                        7 => (Some(vec![99]), vec![255]),
                        _ => (None, vec![255]),
                    };
                    compare!(
                        rtx.import_table_with_range::<Ordinary, _>(
                            &real_source,
                            from.clone(),
                            to.clone()
                        ),
                        stx.import_table_with_range::<Ordinary, _>(
                            &ssource,
                            from.clone(),
                            to.clone()
                        ),
                        "range_ordinary"
                    );
                    compare!(
                        rtx.import_table_with_range::<Duplicates, _>(
                            &real_source,
                            from.clone(),
                            to.clone()
                        ),
                        stx.import_table_with_range::<Duplicates, _>(&ssource, from, to),
                        "range_duplicates"
                    );
                }
                9 => {
                    compare!(
                        rtx.put::<Ordinary>(vec![255], value(1, 1)),
                        stx.put::<Ordinary>(vec![255], value(1, 1)),
                        "seed_append_conflict"
                    );
                    compare!(
                        rtx.import_table::<Ordinary, _>(&real_source),
                        stx.import_table::<Ordinary, _>(&ssource),
                        "table_append_conflict"
                    );
                    compare!(
                        rtx.put::<Duplicates>(vec![255], value(1, 1)),
                        stx.put::<Duplicates>(vec![255], value(1, 1)),
                        "seed_dup_append_conflict"
                    );
                    compare!(
                        rtx.import_dupsort::<Duplicates, _>(&real_source),
                        stx.import_dupsort::<Duplicates, _>(&ssource),
                        "dupsort_append_conflict"
                    );
                }
                _ => unreachable!(),
            }
            // Do not overwrite the source state; each scenario starts from the same fixture.
            rtx.abort();
            stx.abort();
            count(&mut report.counters, "importer.scenarios");
        }
        report.snapshots.push(fs::read(path.join("stub/reth-dst-db.snapshot"))?);
        Ok(())
    }

    fn assert_no_old_readers<DB: Database>(db: &DB) -> Fallible<()> {
        db.reader_check()?;
        let last = db.last_txnid().ok_or_else(|| io::Error::other("missing committed txnid"))?;
        assert!(
            db.oldest_reader_txnid().is_none_or(|oldest| oldest >= last),
            "closed reader still pins an older transaction"
        );
        Ok(())
    }

    fn serialized_writers(path: &Path, report: &mut Report) -> Fallible<()> {
        for how in [Finish::Commit, Finish::Durable, Finish::Abort, Finish::Drop] {
            let case = path.join(format!("{how:?}"));
            let real = create_real(&case.join("mdbx"))?;
            let stub = Arc::new(create_stub(&case.join("stub"))?);
            let old = stub.tx()?;
            let before = dump(&old)?;
            let first = stub.tx_mut()?;
            first.put::<Ordinary>(vec![1], value(1, 1))?;
            first.put::<Duplicates>(vec![1], value(1, 1))?;
            let second_db = dst::DatabaseEnv::open(
                &case.join("stub"),
                mdbx::DatabaseEnvKind::RW,
                mdbx::DatabaseArguments::test(),
            )?;
            let (started_tx, started_rx) = mpsc::channel();
            let (acquired_tx, acquired_rx) = mpsc::channel();
            let (done_tx, done_rx) = mpsc::channel();
            let worker = thread::spawn(move || -> Fallible<()> {
                started_tx.send(())?;
                let second = second_db.tx_mut()?;
                acquired_tx.send(())?;
                second.put::<Ordinary>(vec![2], value(2, 2))?;
                second.put::<Duplicates>(vec![2], value(1, 2))?;
                second.commit_durable()?;
                done_tx.send(())?;
                Ok(())
            });
            started_rx.recv_timeout(Duration::from_secs(5))?;
            // Virtual time advances only once the competing writer has no runnable work.
            // Thus the competitor must reach its writer wait, not merely announce an attempt.
            thread::sleep(Duration::from_millis(1));
            assert_eq!(
                acquired_rx.try_recv(),
                Err(mpsc::TryRecvError::Empty),
                "second writer acquired before first completed: {how:?}"
            );
            assert_eq!(dump(&old)?, before, "reader saw pending first writer");
            match finish(first, how) {
                Ok(()) => (),
                Err(error) => panic!("first writer failed: {error:?}"),
            }
            acquired_rx.recv_timeout(Duration::from_secs(5))?;
            done_rx.recv_timeout(Duration::from_secs(5))?;
            match worker.join() {
                Ok(result) => result?,
                Err(panic) => std::panic::resume_unwind(panic),
            }
            assert_eq!(dump(&old)?, before, "pinned reader changed after both writer completions");
            // Native MDBX is the serial reference; blocking it inside the simulator would stall
            // the scheduler, so only the stub executes the contending actor interleaving.
            let first = real.tx_mut()?;
            first.put::<Ordinary>(vec![1], value(1, 1))?;
            first.put::<Duplicates>(vec![1], value(1, 1))?;
            match finish(first, how) {
                Ok(()) => (),
                Err(error) => panic!("native first writer failed: {error:?}"),
            }
            let second = real.tx_mut()?;
            second.put::<Ordinary>(vec![2], value(2, 2))?;
            second.put::<Duplicates>(vec![2], value(1, 2))?;
            second.commit_durable()?;
            let expected = dump(&real.tx()?)?;
            assert_eq!(
                dump(&stub.tx()?)?,
                expected,
                "serialized writers differ from native serial trace: {how:?}"
            );
            drop(old);
            let latest_reader = stub.tx()?;
            latest_reader.commit()?;
            // Advance with a real mutation: an empty MDBX commit need not advance its txnid.
            // A leaked final reader would then remain older than the latest committed state.
            let advance = stub.tx_mut()?;
            advance.put::<Ordinary>(vec![3], value(3, 3))?;
            advance.commit_durable()?;
            assert_no_old_readers(&stub)?;
            let advance = real.tx_mut()?;
            advance.put::<Ordinary>(vec![3], value(3, 3))?;
            advance.commit_durable()?;
            assert_no_old_readers(&real)?;
            assert_eq!(dump(&stub.tx()?)?, dump(&real.tx()?)?, "reader closure advancement");
            count(&mut report.counters, "reader_lifecycle.effectful_advance_checks");
            report.journal.push(format!("serialized_writers:{how:?}:{expected:?}"));
            report.snapshots.push(fs::read(case.join("stub/reth-dst-db.snapshot"))?);
            count(
                &mut report.counters,
                format!("serialized_writers.{how:?}.blocked_then_acquired"),
            );
            count(&mut report.counters, "serialized_writers.pinned_reader_checks");
        }
        Ok(())
    }

    fn readonly_secondary(path: &Path, report: &mut Report) -> Fallible<()> {
        let native_path = path.with_extension("mdbx");
        drop(create_real(&native_path)?);
        // Native RO and RW handles are never open together for the same path.
        let native = mdbx::DatabaseEnv::open(
            &native_path,
            mdbx::DatabaseEnvKind::RO,
            mdbx::DatabaseArguments::test(),
        )?;
        let readonly_error = native.tx_mut().map(|_| ()).map_err(failure);
        assert_eq!(
            readonly_error,
            Err(Failure::Code("init_tx", mdbx::Error::Access.to_err_code()))
        );
        let primary = create_stub(path)?;
        let first = primary.tx_mut()?;
        first.put::<Ordinary>(vec![1], value(1, 1))?;
        first.commit_durable()?;
        let secondary = dst::DatabaseEnv::open(
            path,
            mdbx::DatabaseEnvKind::RO,
            mdbx::DatabaseArguments::test(),
        )?;
        assert_eq!(secondary.is_read_only().map_err(failure), Ok(true));
        assert_eq!(native.is_read_only()?, secondary.is_read_only()?);
        assert_eq!(secondary.tx_mut().map(|_| ()).map_err(failure), readonly_error);
        count(&mut report.counters, "readonly_secondary.native_ro_write_rejection_checks");
        let pinned = secondary.tx()?;
        let before = dump(&pinned)?;
        let other_writer = dst::DatabaseEnv::open(
            path,
            mdbx::DatabaseEnvKind::RW,
            mdbx::DatabaseArguments::test(),
        )?;
        let write = other_writer.tx_mut()?;
        write.put::<Ordinary>(vec![2], value(2, 2))?;
        assert_eq!(dump(&secondary.tx()?)?, before, "secondary saw an uncommitted write");
        write.commit_durable()?;
        assert_eq!(dump(&pinned)?, before, "secondary pinned reader changed after commit");
        assert_eq!(
            secondary.tx()?.get::<Ordinary>(vec![2])?,
            Some(value(2, 2)),
            "fresh secondary reader missed commit"
        );
        drop((primary, other_writer));
        assert_eq!(
            secondary.tx()?.get::<Ordinary>(vec![2])?,
            Some(value(2, 2)),
            "secondary did not retain environment after primary drop"
        );
        drop((pinned, secondary));
        let standalone = dst::DatabaseEnv::open(
            path,
            mdbx::DatabaseEnvKind::RO,
            mdbx::DatabaseArguments::test(),
        )?;
        assert_eq!(
            dst::DatabaseEnv::open(
                path,
                mdbx::DatabaseEnvKind::RW,
                mdbx::DatabaseArguments::test()
            )
            .map(|_| ())
            .map_err(failure),
            Err(failure(DatabaseError::Other(
                "cannot upgrade a live read-only DST environment".into()
            )))
        );
        drop(standalone);
        let reopened = create_stub(path)?;
        assert_eq!(reopened.tx()?.get::<Ordinary>(vec![2])?, Some(value(2, 2)));
        report.snapshots.push(fs::read(path.join("reth-dst-db.snapshot"))?);
        count(&mut report.counters, "readonly_secondary.shared_commit_snapshot_lifetime_checks");
        Ok(())
    }

    #[derive(Debug)]
    struct MissingTable;

    impl Table for MissingTable {
        const NAME: &'static str = "DifferentialUnregistered";
        const DUPSORT: bool = false;
        type Key = Vec<u8>;
        type Value = B256;
    }

    fn missing_table(path: &Path, report: &mut Report) -> Fallible<()> {
        let real = create_real(&path.join("mdbx"))?;
        let stub = create_stub(&path.join("stub"))?;
        let rtx = real.tx_mut()?;
        let stx = stub.tx_mut()?;
        macro_rules! compare {
            ($r:expr, $s:expr, $label:expr) => {{
                let native = $r.map_err(failure);
                let simulated = $s.map_err(failure);
                assert_eq!(native, Err(Failure::Code("open", -30798)), "missing table {}", $label);
                assert_eq!(native, simulated, "missing table parity {}", $label);
                report.journal.push(format!("missing_table:{}:{native:?}", $label));
                count(&mut report.counters, "missing_table.open_not_found_checks");
            }};
        }
        compare!(rtx.get::<MissingTable>(vec![1]), stx.get::<MissingTable>(vec![1]), "get");
        compare!(
            rtx.get_by_encoded_key::<MissingTable>(&vec![1]),
            stx.get_by_encoded_key::<MissingTable>(&vec![1]),
            "get_encoded"
        );
        compare!(rtx.entries::<MissingTable>(), stx.entries::<MissingTable>(), "entries");
        compare!(
            rtx.cursor_read::<MissingTable>().map(|_| ()),
            stx.cursor_read::<MissingTable>().map(|_| ()),
            "read_cursor"
        );
        compare!(
            rtx.cursor_write::<MissingTable>().map(|_| ()),
            stx.cursor_write::<MissingTable>().map(|_| ()),
            "write_cursor"
        );
        compare!(
            rtx.put::<MissingTable>(vec![1], value(1, 1)),
            stx.put::<MissingTable>(vec![1], value(1, 1)),
            "put"
        );
        compare!(
            rtx.append::<MissingTable>(vec![1], value(1, 1)),
            stx.append::<MissingTable>(vec![1], value(1, 1)),
            "append"
        );
        compare!(
            rtx.delete::<MissingTable>(vec![1], None),
            stx.delete::<MissingTable>(vec![1], None),
            "delete"
        );
        compare!(rtx.clear::<MissingTable>(), stx.clear::<MissingTable>(), "clear");
        assert_eq!(dump(&rtx)?, dump(&stx)?, "missing table operations changed registered tables");
        rtx.abort();
        stx.abort();
        let rtx = real.tx()?;
        let stx = stub.tx()?;
        compare!(
            rtx.get::<MissingTable>(vec![1]),
            stx.get::<MissingTable>(vec![1]),
            "readonly_get"
        );
        compare!(rtx.entries::<MissingTable>(), stx.entries::<MissingTable>(), "readonly_entries");
        compare!(
            rtx.cursor_read::<MissingTable>().map(|_| ()),
            stx.cursor_read::<MissingTable>().map(|_| ()),
            "readonly_cursor"
        );
        Ok(())
    }

    pub(super) fn escaped_cursor_child(path: &Path, how: Finish, write: bool) -> Fallible<()> {
        let db = create_stub(path)?;
        let tx = db.tx_mut()?;
        let mut cursor = tx.cursor_write::<Ordinary>()?;
        cursor.upsert(vec![1], &value(1, 1))?;
        finish(tx, how).map_err(|error| io::Error::other(format!("finish failed: {error:?}")))?;
        // Terminate from the hook so a poisoned simulation mutex cannot cause a second panic.
        std::panic::set_hook(Box::new(|info| {
            let message = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            eprintln!("{message}");
            process::exit(if message == "DST cursor used after its transaction ended" {
                87
            } else {
                101
            });
        }));
        if write {
            cursor.upsert(vec![99], &value(9, 9))?;
        } else {
            cursor.current()?;
        }
        Err(io::Error::other("escaped cursor operation did not panic").into())
    }

    fn continued_cursor<DB: Database>(
        db: &DB,
        how: Finish,
        before_close: impl FnOnce() -> Fallible<()>,
    ) -> Fallible<String> {
        let tx = db.tx_mut()?;
        let mut cursor = tx.cursor_write::<Ordinary>()?;
        cursor.upsert(vec![1], &value(1, 1))?;
        finish(tx, how).map_err(|error| io::Error::other(format!("finish failed: {error:?}")))?;
        let read = cursor.current().map_err(failure);
        let write = cursor.upsert(vec![99], &value(9, 9)).map_err(failure);
        let current = cursor.current().map_err(failure);
        let pending = dump(&db.tx()?).map_err(failure);
        before_close()?;
        drop(cursor);
        let rolled_back = dump(&db.tx()?).map_err(failure);
        Ok(format!("{read:?};{write:?};{current:?};{pending:?};{rolled_back:?}"))
    }

    pub(super) fn continued_cursor_child(backend: &str, path: &Path, how: Finish) -> Fallible<()> {
        let outcome = match backend {
            "mdbx" => continued_cursor(&create_real(path)?, how, || Ok(()))?,
            "stub" => {
                let db = Arc::new(create_stub(path)?);
                let competing_db = Arc::clone(&db);
                let (started_tx, started_rx) = mpsc::channel();
                let (acquired_tx, acquired_rx) = mpsc::channel();
                let mut worker = None;
                let outcome = continued_cursor(&*db, how, || {
                    worker = Some(thread::spawn(move || -> Fallible<()> {
                        started_tx.send(())?;
                        let tx = competing_db.tx_mut()?;
                        acquired_tx.send(())?;
                        tx.abort();
                        Ok(())
                    }));
                    started_rx.recv_timeout(Duration::from_secs(5))?;
                    thread::sleep(Duration::from_millis(1));
                    assert_eq!(
                        acquired_rx.try_recv(),
                        Err(mpsc::TryRecvError::Empty),
                        "writer acquired while an escaped cursor retained the transaction"
                    );
                    Ok(())
                })?;
                acquired_rx.recv_timeout(Duration::from_secs(5))?;
                let Some(worker) = worker else {
                    return Err(io::Error::other("competing writer was not started").into());
                };
                match worker.join() {
                    Ok(result) => result?,
                    Err(panic) => std::panic::resume_unwind(panic),
                }
                outcome
            }
            _ => return Err(io::Error::other("unknown continued cursor backend").into()),
        };
        fs::write(path.with_extension("outcome"), outcome)?;
        Ok(())
    }

    fn escaped_cursors(path: &Path, report: &mut Report) -> Fallible<()> {
        for how in ["commit", "durable"] {
            for action in ["read", "write"] {
                let output = child_output(
                    Command::new(env::current_exe()?)
                        .arg("--escaped-cursor-child")
                        .arg(path.join(format!("{how}-{action}")))
                        .arg(how)
                        .arg(action),
                )?;
                assert_eq!(
                    output.status.code(),
                    Some(87),
                    "escaped cursor {how}/{action}: {output:?}"
                );
                assert_eq!(output.stdout, b"", "escaped cursor child stdout");
                assert_eq!(
                    output.stderr, b"DST cursor used after its transaction ended\n",
                    "escaped cursor {how}/{action} panic"
                );
                count(&mut report.counters, format!("escaped_cursor.{how}.{action}.panics"));
            }
        }
        for how in ["abort", "drop"] {
            let mut reference = None;
            for backend in ["mdbx", "stub"] {
                let case = path.join(format!("{how}-{backend}"));
                let output = child_output(
                    Command::new(env::current_exe()?)
                        .arg("--continued-cursor-child")
                        .arg(backend)
                        .arg(&case)
                        .arg(how),
                )?;
                fs::write(case.with_extension("stdout"), &output.stdout)?;
                fs::write(case.with_extension("stderr"), &output.stderr)?;
                assert!(output.status.success(), "continued cursor {how}/{backend}: {output:?}");
                let outcome = fs::read(case.with_extension("outcome"))?;
                if let Some(native) = &reference {
                    assert_eq!(&outcome, native, "continued cursor {how} native/stub results");
                } else {
                    reference = Some(outcome);
                }
            }
            count(
                &mut report.counters,
                format!("continued_cursor.{how}.read_write_rollback_checks"),
            );
        }
        Ok(())
    }

    pub(super) fn run(path: &Path, report: &mut Report) -> Fallible<()> {
        fs::create_dir_all(path)?;
        fs::write(path.join("progress.txt"), "variable-length values and boundary keys\n")?;
        missing_table(&path.join("missing"), report)?;
        boundary_bytes(&path.join("bytes"), report)?;
        fs::write(path.join("progress.txt"), "TableImporter defaults\n")?;
        importers(&path.join("importers"), report)?;
        fs::write(path.join("progress.txt"), "isolated escaped cursor panic checks\n")?;
        escaped_cursors(&path.join("escaped"), report)?;
        fs::write(path.join("progress.txt"), "selected-runtime writer contention\n")?;
        serialized_writers(&path.join("writers"), report)?;
        fs::write(path.join("progress.txt"), "same-execution read-only secondary\n")?;
        readonly_secondary(&path.join("readonly"), report)?;
        fs::write(path.join("progress.txt"), "complete\n")?;
        Ok(())
    }
}
