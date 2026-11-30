mod production {
    use super::*;
    use alloy_primitives::{keccak256, Address, U256};
    use reth_db::{
        table::{Compress, Encode},
        tables::{self, RawDupSort, RawTable},
    };
    use reth_primitives_traits::{Account, StorageEntry};

    type Bytes = Vec<(Vec<u8>, Vec<u8>)>;
    type TrieNode = <tables::AccountsTrie as Table>::Value;
    type TrieKey = <tables::AccountsTrie as Table>::Key;
    type StorageNode = <tables::StoragesTrie as Table>::Value;
    type StorageSubKey = <tables::StoragesTrie as DupSort>::SubKey;

    fn rows<T: Table, TX: DbTx>(tx: &TX) -> Result<Vec<(T::Key, T::Value)>, DatabaseError> {
        tx.cursor_read::<T>()?.walk(None)?.collect()
    }

    fn encoded<T: Table>(rows: &[(T::Key, T::Value)]) -> Bytes {
        rows.iter()
            .map(|(key, value)| {
                let mut compressed = Vec::new();
                value.compress_to_buf(&mut compressed);
                (key.clone().encode().as_ref().to_vec(), compressed)
            })
            .collect()
    }

    fn check_typed<T: Table, R: DbTx, S: DbTx>(
        real: &R,
        stub: &S,
        report: &mut Report,
    ) -> Fallible<Bytes>
    where
        T::Value: PartialEq,
    {
        let r = rows::<T, _>(real)?;
        let s = rows::<T, _>(stub)?;
        assert_eq!(r, s, "production typed rows {}", T::NAME);
        assert_eq!(real.entries::<T>()?, r.len(), "native typed entry count {}", T::NAME);
        assert_eq!(stub.entries::<T>()?, s.len(), "stub typed entry count {}", T::NAME);
        for (key, _) in &r {
            assert_eq!(
                real.get::<T>(key.clone()).map_err(failure),
                stub.get::<T>(key.clone()).map_err(failure),
                "production typed get {}",
                T::NAME
            );
            assert_eq!(
                real.get_by_encoded_key::<T>(&key.clone().encode()).map_err(failure),
                stub.get_by_encoded_key::<T>(&key.clone().encode()).map_err(failure),
                "production encoded get {}",
                T::NAME
            );
            let mut rc = real.cursor_read::<T>()?;
            let mut sc = stub.cursor_read::<T>()?;
            assert_eq!(
                rc.seek_exact(key.clone()).map_err(failure),
                sc.seek_exact(key.clone()).map_err(failure),
                "production typed seek {}",
                T::NAME
            );
            count(&mut report.counters, "production.typed_get_seek_checks");
        }
        count(&mut report.counters, format!("production.{}.typed_dump_checks", T::NAME));
        Ok(encoded::<T>(&r))
    }

    fn check_table<T: Table, R: DbTx, S: DbTx>(
        real: &R,
        stub: &S,
        report: &mut Report,
    ) -> Fallible<()>
    where
        T::Value: PartialEq,
    {
        let expected = check_typed::<T, _, _>(real, stub, report)?;
        let raw = rows::<RawTable<T>, _>(real)?
            .into_iter()
            .map(|(key, value)| (key.into_key(), value.into_value()))
            .collect::<Bytes>();
        let actual = rows::<RawTable<T>, _>(stub)?
            .into_iter()
            .map(|(key, value)| (key.into_key(), value.into_value()))
            .collect::<Bytes>();
        assert_eq!(raw, actual, "production compressed rows {}", T::NAME);
        assert_eq!(raw, expected, "production codec roundtrip {}", T::NAME);
        report.journal.push(format!("production:{}:{raw:?}", T::NAME));
        count(&mut report.counters, "production.compressed_roundtrip_checks");
        Ok(())
    }

    fn check_dups<T: DupSort, R: DbTx, S: DbTx>(
        real: &R,
        stub: &S,
        report: &mut Report,
    ) -> Fallible<()>
    where
        T::Value: PartialEq,
    {
        let expected = check_typed::<T, _, _>(real, stub, report)?;
        let raw = rows::<RawDupSort<T>, _>(real)?
            .into_iter()
            .map(|(key, value)| (key.into_key(), value.into_value()))
            .collect::<Bytes>();
        let actual = rows::<RawDupSort<T>, _>(stub)?
            .into_iter()
            .map(|(key, value)| (key.into_key(), value.into_value()))
            .collect::<Bytes>();
        assert_eq!(raw, actual, "production compressed duplicates {}", T::NAME);
        assert_eq!(raw, expected, "production duplicate codec roundtrip {}", T::NAME);
        report.journal.push(format!("production:{}:{raw:?}", T::NAME));
        count(&mut report.counters, "production.compressed_roundtrip_checks");
        Ok(())
    }

    fn check<R: DbTx, S: DbTx>(real: &R, stub: &S, report: &mut Report) -> Fallible<()> {
        check_table::<tables::PlainAccountState, _, _>(real, stub, report)?;
        check_dups::<tables::PlainStorageState, _, _>(real, stub, report)?;
        check_table::<tables::HashedAccounts, _, _>(real, stub, report)?;
        check_dups::<tables::HashedStorages, _, _>(real, stub, report)?;
        check_table::<tables::AccountsTrie, _, _>(real, stub, report)?;
        check_dups::<tables::StoragesTrie, _, _>(real, stub, report)
    }

    pub(super) fn run(path: &Path, report: &mut Report) -> Fallible<()> {
        fs::create_dir_all(path)?;
        let real_path = path.join("mdbx");
        let stub_path = path.join("stub");
        let real = mdbx::init_db(&real_path, mdbx::DatabaseArguments::test())?;
        let stub = dst::init_db(&stub_path, mdbx::DatabaseArguments::test())?;
        let rpin = real.tx()?;
        let spin = stub.tx()?;
        let rtx = real.tx_mut()?;
        let stx = stub.tx_mut()?;
        macro_rules! compare {
            ($r:expr, $s:expr, $label:expr) => {{
                fs::write(path.join("last-operation.txt"), format!("{}\n", $label))?;
                let r = $r.map_err(failure);
                let s = $s.map_err(failure);
                assert_eq!(r, s, "production {}", $label);
                assert!(r.is_ok(), "production operation must succeed: {}", $label);
                report.journal.push(format!("production:{}:{r:?}", $label));
                count(&mut report.counters, "production.operations");
                check(&rtx, &stx, report)?;
            }};
        }
        let accounts = [
            Account::new(0, U256::ZERO, None),
            Account::new(1, U256::ONE, Some(B256::ZERO)),
            Account::new(127, U256::from(255), Some(keccak256([]))),
            Account::new(255, U256::from(256), None),
            Account::new(256, U256::MAX, Some(B256::repeat_byte(0xff))),
            Account::new(u64::MAX, U256::from(1u64 << 63), Some(B256::with_last_byte(1))),
        ];
        for (index, account) in accounts.iter().enumerate() {
            let address = Address::with_last_byte(u8::try_from(index)?);
            let hashed = keccak256(address);
            compare!(
                rtx.put::<tables::PlainAccountState>(address, account.clone()),
                stx.put::<tables::PlainAccountState>(address, account.clone()),
                format!("plain account {index}")
            );
            compare!(
                rtx.cursor_write::<tables::HashedAccounts>()?.upsert(hashed, account),
                stx.cursor_write::<tables::HashedAccounts>()?.upsert(hashed, account),
                format!("hashed account {index}")
            );
        }
        for address_byte in [0, 1, 255] {
            let address = Address::with_last_byte(address_byte);
            let hashed = keccak256(address);
            for key_byte in [0, 1, 255] {
                // Equal storage subkeys with distinct compressed U256 tails must remain distinct.
                for value in [U256::ZERO, U256::ONE, U256::from(256), U256::MAX] {
                    let entry = StorageEntry::new(B256::with_last_byte(key_byte), value);
                    compare!(
                        rtx.put::<tables::PlainStorageState>(address, entry),
                        stx.put::<tables::PlainStorageState>(address, entry),
                        format!("plain storage {address_byte}/{key_byte}/{value}")
                    );
                    compare!(
                        rtx.cursor_dup_write::<tables::HashedStorages>()?.upsert(hashed, &entry),
                        stx.cursor_dup_write::<tables::HashedStorages>()?.upsert(hashed, &entry),
                        format!("hashed storage {address_byte}/{key_byte}/{value}")
                    );
                }
            }
        }
        let paths = [vec![], vec![0], vec![1], vec![1, 0], vec![1, 2], vec![15; 64]];
        for (index, nibbles) in paths.iter().enumerate() {
            let branch = TrieNode::new(
                3u16,
                1u16,
                2u16,
                vec![B256::with_last_byte(u8::try_from(index)?)],
                if index % 2 == 0 { None } else { Some(B256::repeat_byte(0xab)) },
            );
            compare!(
                rtx.put::<tables::AccountsTrie>(TrieKey::from(nibbles.clone()), branch.clone()),
                stx.put::<tables::AccountsTrie>(TrieKey::from(nibbles.clone()), branch.clone()),
                format!("account trie nibbles={nibbles:?}")
            );
            for node in [TrieNode::default(), branch] {
                let entry = StorageNode { nibbles: StorageSubKey::from(nibbles.clone()), node };
                compare!(
                    rtx.put::<tables::StoragesTrie>(B256::ZERO, entry.clone()),
                    stx.put::<tables::StoragesTrie>(B256::ZERO, entry.clone()),
                    format!("storage trie nibbles={nibbles:?} node={:?}", entry.node)
                );
            }
        }
        for address_byte in [0, 1, 255] {
            let address = Address::with_last_byte(address_byte);
            let hashed = keccak256(address);
            for key_byte in [0, 1, 2, 255] {
                let subkey = B256::with_last_byte(key_byte);
                compare!(
                    rtx.cursor_dup_read::<tables::PlainStorageState>()?
                        .seek_by_key_subkey(address, subkey),
                    stx.cursor_dup_read::<tables::PlainStorageState>()?
                        .seek_by_key_subkey(address, subkey),
                    format!("plain storage subkey seek {address_byte}/{key_byte}")
                );
                compare!(
                    rtx.cursor_dup_read::<tables::HashedStorages>()?
                        .seek_by_key_subkey(hashed, subkey),
                    stx.cursor_dup_read::<tables::HashedStorages>()?
                        .seek_by_key_subkey(hashed, subkey),
                    format!("hashed storage subkey seek {address_byte}/{key_byte}")
                );
            }
        }
        for nibbles in &paths {
            compare!(
                rtx.cursor_dup_read::<tables::StoragesTrie>()?
                    .seek_by_key_subkey(B256::ZERO, StorageSubKey::from(nibbles.clone())),
                stx.cursor_dup_read::<tables::StoragesTrie>()?
                    .seek_by_key_subkey(B256::ZERO, StorageSubKey::from(nibbles.clone())),
                format!("storage trie subkey seek {nibbles:?}")
            );
        }
        compare!(
            rtx.delete::<tables::PlainAccountState>(Address::ZERO, Some(accounts[1].clone())),
            stx.delete::<tables::PlainAccountState>(Address::ZERO, Some(accounts[1].clone())),
            "ordinary mismatching account delete"
        );
        compare!(
            rtx.delete::<tables::PlainAccountState>(Address::ZERO, Some(accounts[0].clone())),
            stx.delete::<tables::PlainAccountState>(Address::ZERO, Some(accounts[0].clone())),
            "ordinary matching account delete"
        );
        compare!(
            rtx.delete::<tables::PlainStorageState>(
                Address::ZERO,
                Some(StorageEntry::new(B256::ZERO, U256::ONE))
            ),
            stx.delete::<tables::PlainStorageState>(
                Address::ZERO,
                Some(StorageEntry::new(B256::ZERO, U256::ONE))
            ),
            "delete one full storage duplicate"
        );
        compare!(
            rtx.delete::<tables::HashedStorages>(keccak256(Address::with_last_byte(255)), None),
            stx.delete::<tables::HashedStorages>(keccak256(Address::with_last_byte(255)), None),
            "delete all hashed storage duplicates"
        );
        let mut rc = rtx.cursor_dup_write::<tables::StoragesTrie>()?;
        let mut sc = stx.cursor_dup_write::<tables::StoragesTrie>()?;
        compare!(
            rc.seek_by_key_subkey(B256::ZERO, StorageSubKey::from(vec![1, 0])),
            sc.seek_by_key_subkey(B256::ZERO, StorageSubKey::from(vec![1, 0])),
            "position production trie cursor for delete"
        );
        compare!(rc.delete_current(), sc.delete_current(), "production trie cursor delete");
        drop((rc, sc));
        check(&rpin, &spin, report)?;
        assert_eq!(rpin.entries::<tables::PlainAccountState>()?, 0);
        assert_eq!(spin.entries::<tables::PlainAccountState>()?, 0);
        assert_eq!(rpin.entries::<tables::PlainStorageState>()?, 0);
        assert_eq!(spin.entries::<tables::PlainStorageState>()?, 0);
        let committed_real = rtx.commit_durable().map_err(failure);
        let committed_stub = stx.commit_durable().map_err(failure);
        assert_eq!(committed_real, committed_stub, "production durable commit");
        assert!(committed_real.is_ok(), "production commit must succeed");
        check(&real.tx()?, &stub.tx()?, report)?;
        report.snapshots.push(fs::read(stub_path.join("reth-dst-db.snapshot"))?);
        drop((rpin, spin, real, stub));
        let real = mdbx::init_db(&real_path, mdbx::DatabaseArguments::test())?;
        let stub = dst::init_db(&stub_path, mdbx::DatabaseArguments::test())?;
        check(&real.tx()?, &stub.tx()?, report)?;
        count(&mut report.counters, "production.default_tables_commit_reopen_checks");
        Ok(())
    }
}
