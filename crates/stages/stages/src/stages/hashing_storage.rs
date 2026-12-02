use alloy_primitives::{keccak256, Address, B256};
use reth_concurrency::sync::rayon::{self, prelude::*};
use reth_config::config::{EtlConfig, HashingConfig};
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW},
    models::{BlockNumberAddress, CompactU256},
    table::Decompress,
    tables,
    transaction::{DbTx, DbTxMut},
};
use reth_etl::Collector;
use reth_primitives_traits::StorageEntry;
use reth_provider::{DBProvider, HashingWriter, StatsReader};
use reth_stages_api::{
    BlockRangeOutput, EntitiesCheckpoint, ExecInput, ExecOutput, Stage, StageCheckpoint,
    StageError, StageId, StorageHashingCheckpoint, UnwindInput, UnwindOutput,
};
use reth_storage_api::StorageSettingsCache;
use reth_storage_errors::provider::ProviderResult;
use std::fmt::Debug;
use tracing::*;

/// Number of plain storage entries read per batch when hashing all storage.
///
/// At most three batches are in memory at once: one being read, one being hashed and one being
/// inserted into the ETL collector.
const CLEAN_BATCH_SIZE: usize = 16 * 1024;

/// Number of storage entries hashed per rayon task.
const HASH_CHUNK_SIZE: usize = 1024;

/// Storage hashing stage hashes plain storage.
/// This is preparation before generating intermediate hashes and calculating Merkle tree root.
#[derive(Debug)]
pub struct StorageHashingStage {
    /// The threshold (in number of blocks) for switching between incremental
    /// hashing and full storage hashing.
    pub clean_threshold: u64,
    /// The maximum number of slots to process before committing during unwind.
    pub commit_threshold: u64,
    /// The maximum number of changeset entries to process before committing. The stage commits
    /// after either `commit_threshold` blocks or `commit_entries` entries, whichever comes first.
    pub commit_entries: u64,
    /// ETL configuration
    pub etl_config: EtlConfig,
}

impl StorageHashingStage {
    /// Create new instance of [`StorageHashingStage`].
    pub const fn new(config: HashingConfig, etl_config: EtlConfig) -> Self {
        Self {
            clean_threshold: config.clean_threshold,
            commit_threshold: config.commit_threshold,
            commit_entries: config.commit_entries,
            etl_config,
        }
    }
}

impl Default for StorageHashingStage {
    fn default() -> Self {
        Self {
            clean_threshold: 500_000,
            commit_threshold: 100_000,
            commit_entries: 30_000_000,
            etl_config: EtlConfig::default(),
        }
    }
}

impl<Provider> Stage<Provider> for StorageHashingStage
where
    Provider: DBProvider<Tx: DbTxMut> + HashingWriter + StatsReader + StorageSettingsCache,
{
    /// Return the id of the stage
    fn id(&self) -> StageId {
        StageId::StorageHashing
    }

    /// Execute the stage.
    fn execute(&mut self, provider: &Provider, input: ExecInput) -> Result<ExecOutput, StageError> {
        let tx = provider.tx_ref();
        if input.target_reached() {
            return Ok(ExecOutput::done(input.checkpoint()))
        }

        // If use_hashed_state is enabled, execution writes directly to `HashedStorages`,
        // so this stage becomes a no-op.
        if provider.cached_storage_settings().use_hashed_state() {
            return Ok(ExecOutput::done(input.checkpoint().with_block_number(input.target())));
        }

        // Use the total remaining range to decide clean vs incremental.
        let total_range = input.target() - input.checkpoint().block_number;
        let from_block = input.next_block();

        if total_range > self.clean_threshold || from_block == 1 {
            // if there are more blocks than threshold it is faster to go over Plain state and
            // hash all storage otherwise take changesets aggregate the sets and apply
            // hashing to HashedStorages table. Also, if we start from genesis, we need to
            // hash from scratch, as genesis accounts are not in changeset, along with their
            // storages.

            // clear table, load all entries and hash them
            tx.clear::<tables::HashedStorages>()?;

            let mut storage_cursor = tx.cursor_read::<tables::PlainStorageState>()?;
            let mut collector =
                Collector::new(self.etl_config.file_size, self.etl_config.dir.clone());
            collect_hashed_storage(&mut storage_cursor, &mut collector)?;
            info!(target: "sync::stages::hashing_storage", "Hashed {} entries", collector.len());

            let total_hashes = collector.len();
            let interval = (total_hashes / 10).max(1);
            let mut index = 0usize;
            let mut cursor = tx.cursor_dup_write::<tables::HashedStorages>()?;
            collector.for_each_sorted(|addr_key, value| -> Result<(), StageError> {
                if index > 0 && index.is_multiple_of(interval) {
                    info!(
                        target: "sync::stages::hashing_storage",
                        progress = %format_args!("{:.2}%", (index as f64 / total_hashes as f64) * 100.0),
                        "Inserting hashes"
                    );
                }
                index += 1;

                cursor.append_dup(
                    B256::from_slice(&addr_key[..32]),
                    StorageEntry {
                        key: B256::from_slice(&addr_key[32..]),
                        value: CompactU256::decompress(value)?.into(),
                    },
                )?;
                Ok(())
            })?;

            let checkpoint = StageCheckpoint::new(input.target())
                .with_storage_hashing_stage_checkpoint(StorageHashingCheckpoint {
                    progress: stage_checkpoint_progress(provider)?,
                    ..Default::default()
                });

            Ok(ExecOutput::done(checkpoint))
        } else {
            // Stream changesets entry-by-entry, bounded by both block count
            // (commit_threshold) and entry count (commit_entries), whichever comes first.
            let BlockRangeOutput { block_range, is_final_range } =
                input.next_block_range_with_threshold(self.commit_threshold);
            let (from_block, to_block) = block_range.into_inner();

            let mut changeset_cursor = tx.cursor_read::<tables::StorageChangeSets>()?;
            let mut changed = Vec::new();
            let mut total_entries = 0u64;
            let mut last_block = from_block;

            for entry in
                changeset_cursor.walk_range(BlockNumberAddress::range(from_block..=to_block))?
            {
                let (BlockNumberAddress((block_number, address)), storage_entry) = entry?;

                // Check the entry limit only at block boundaries so we never
                // checkpoint mid-block (which would skip the remaining entries
                // for that block on the next invocation).
                if block_number != last_block && total_entries >= self.commit_entries {
                    break;
                }

                last_block = block_number;
                changed.push((address, storage_entry.key));
                total_entries += 1;
            }

            changed.par_sort_unstable();
            changed.dedup();
            hash_changed_storage(tx, &changed)?;

            let exhausted = total_entries < self.commit_entries;
            let done = exhausted && is_final_range;
            let progress_block = if exhausted { to_block } else { last_block };

            let checkpoint = StageCheckpoint::new(progress_block)
                .with_storage_hashing_stage_checkpoint(StorageHashingCheckpoint {
                    progress: stage_checkpoint_progress(provider)?,
                    ..Default::default()
                });

            Ok(ExecOutput { checkpoint, done })
        }
    }

    /// Unwind the stage.
    fn unwind(
        &mut self,
        provider: &Provider,
        input: UnwindInput,
    ) -> Result<UnwindOutput, StageError> {
        // NOTE: this runs in both v1 and v2 mode. In v2 mode, execution writes
        // directly to `HashedStorages`, but the unwind must still revert those
        // entries here because `MerkleUnwind` runs after this stage (in unwind
        // order) and needs `HashedStorages` to reflect the target block state
        // before it can verify the state root.
        let (range, unwind_progress, _) =
            input.unwind_block_range_with_threshold(self.commit_threshold);

        provider.unwind_storage_hashing_range(range)?;

        let mut stage_checkpoint =
            input.checkpoint.storage_hashing_stage_checkpoint().unwrap_or_default();

        stage_checkpoint.progress = stage_checkpoint_progress(provider)?;

        Ok(UnwindOutput {
            checkpoint: StageCheckpoint::new(unwind_progress)
                .with_storage_hashing_stage_checkpoint(stage_checkpoint),
        })
    }
}

/// A batch of plain storage entries and their hashed keys.
#[derive(Default)]
struct StorageBatch {
    /// `PlainStorageState` entries, in table order.
    entries: Vec<(Address, StorageEntry)>,
    /// The hashed address followed by the hashed slot of each entry in `entries`, filled by
    /// [`Self::hash`].
    keys: Vec<[u8; 64]>,
}

impl StorageBatch {
    /// Replaces the batch with the next [`CLEAN_BATCH_SIZE`] entries of `walker`.
    fn read<I, E>(&mut self, walker: &mut I) -> Result<(), StageError>
    where
        I: Iterator<Item = Result<(Address, StorageEntry), E>>,
        StageError: From<E>,
    {
        self.entries.clear();
        for entry in walker.take(CLEAN_BATCH_SIZE) {
            self.entries.push(entry?);
        }
        Ok(())
    }

    /// Hashes the addresses and slots of the batch on the rayon pool.
    ///
    /// Entries are sorted by address, so each task hashes an address once for all of its
    /// consecutive slots.
    fn hash(&mut self) {
        self.keys.resize(self.entries.len(), [0; 64]);
        self.entries
            .par_chunks(HASH_CHUNK_SIZE)
            .zip(self.keys.par_chunks_mut(HASH_CHUNK_SIZE))
            .for_each(|(entries, keys)| {
                let mut last = None;
                for ((address, entry), key) in entries.iter().zip(keys) {
                    let hashed_address = hash_address(&mut last, *address);
                    key[..32].copy_from_slice(hashed_address.as_slice());
                    key[32..].copy_from_slice(keccak256(entry.key).as_slice());
                }
            });
    }

    /// Moves the hashed entries of the batch into `collector`, leaving the batch empty.
    fn insert_into(
        &mut self,
        collector: &mut Collector<Vec<u8>, CompactU256>,
    ) -> Result<(), StageError> {
        for (key, (_, entry)) in self.keys.iter().zip(self.entries.drain(..)) {
            collector.insert_encoded(key, CompactU256::from(entry.value))?;
        }
        Ok(())
    }
}

/// Hashes every entry in `PlainStorageState` and inserts it into `collector`, keyed by the hashed
/// address followed by the hashed slot.
///
/// Entries are read in batches of [`CLEAN_BATCH_SIZE`]. While the rayon pool hashes one batch,
/// this thread inserts the previous batch into `collector` and reads the next one, so reading,
/// hashing and inserting overlap. The database is only accessed from this thread.
fn collect_hashed_storage<C>(
    cursor: &mut C,
    collector: &mut Collector<Vec<u8>, CompactU256>,
) -> Result<(), StageError>
where
    C: DbCursorRO<tables::PlainStorageState>,
{
    let mut walker = cursor.walk(None)?.fuse();
    let [mut hashed, mut current, mut next] = std::array::from_fn(|_| StorageBatch::default());
    current.read(&mut walker)?;
    while !current.entries.is_empty() || !hashed.entries.is_empty() {
        rayon::in_place_scope(|scope| {
            scope.spawn(|_| current.hash());
            hashed.insert_into(collector)?;
            next.read(&mut walker)
        })?;
        std::mem::swap(&mut hashed, &mut current);
        std::mem::swap(&mut current, &mut next);
    }
    Ok(())
}

/// Writes the plain value of every slot in `slots`, which must be sorted and unique, to
/// `HashedStorages`, and removes the slots that are zero or not in the plain state.
///
/// The rayon pool hashes the addresses and slots and sorts them by hash while this thread reads
/// their plain values, so hashing overlaps the database reads. The database is only accessed from
/// this thread.
fn hash_changed_storage<TX: DbTx + DbTxMut>(
    tx: &TX,
    slots: &[(Address, B256)],
) -> Result<(), StageError> {
    let hash = || {
        let mut hashed = slots
            .par_chunks(HASH_CHUNK_SIZE)
            .enumerate()
            .flat_map_iter(|(chunk, slots)| {
                let mut last = None;
                slots.iter().enumerate().map(move |(index, (address, slot))| {
                    let hashed_address = hash_address(&mut last, *address);
                    (hashed_address, keccak256(slot), chunk * HASH_CHUNK_SIZE + index)
                })
            })
            .collect::<Vec<_>>();
        // Slots are unique, so an unstable sort is deterministic.
        hashed.par_sort_unstable();
        hashed
    };
    let mut plain_storage = tx.cursor_dup_read::<tables::PlainStorageState>()?;
    let mut read = || {
        slots
            .iter()
            .map(|(address, slot)| {
                Ok(plain_storage
                    .seek_by_key_subkey(*address, *slot)?
                    .filter(|entry| entry.key == *slot)
                    .map(|entry| entry.value)
                    .unwrap_or_default())
            })
            .collect::<Result<Vec<_>, StageError>>()
    };
    let (hashed, values) = if slots.len() < HASH_CHUNK_SIZE {
        // Hashing less than one task's worth of slots is cheaper than waking the rayon pool, such
        // as for the changes of a single block.
        (hash(), read()?)
    } else {
        let mut hashed = Vec::new();
        let values = rayon::in_place_scope(|scope| {
            scope.spawn(|_| hashed = hash());
            read()
        })?;
        (hashed, values)
    };

    let mut hashed_storages = tx.cursor_dup_write::<tables::HashedStorages>()?;
    for (hashed_address, hashed_slot, index) in hashed {
        let value = values[index];
        if let Some(existing) = hashed_storages
            .seek_by_key_subkey(hashed_address, hashed_slot)?
            .filter(|existing| existing.key == hashed_slot)
        {
            if existing.value == value && !value.is_zero() {
                // The slot already holds the new value.
                continue;
            }
            hashed_storages.delete_current()?;
        }
        if !value.is_zero() {
            hashed_storages.upsert(hashed_address, &StorageEntry { key: hashed_slot, value })?;
        }
    }
    Ok(())
}

/// Returns the hash of `address`, reusing the hash in `last` if it is of the same address, and
/// stores the address and its hash in `last`.
///
/// Storage entries are grouped by address, so consecutive entries hash each address only once.
fn hash_address(last: &mut Option<(Address, B256)>, address: Address) -> B256 {
    match *last {
        Some((last_address, hashed)) if last_address == address => hashed,
        _ => last.insert((address, keccak256(address))).1,
    }
}

fn stage_checkpoint_progress(provider: &impl StatsReader) -> ProviderResult<EntitiesCheckpoint> {
    Ok(EntitiesCheckpoint {
        processed: provider.count_entries::<tables::HashedStorages>()? as u64,
        total: provider.count_entries::<tables::PlainStorageState>()? as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        stage_test_suite_ext, ExecuteStageTestRunner, StageTestRunner, TestRunnerError,
        TestStageDB, UnwindStageTestRunner,
    };
    use alloy_primitives::{Address, U256};
    use assert_matches::assert_matches;
    use rand::Rng;
    use reth_db_api::{
        cursor::{DbCursorRW, DbDupCursorRO},
        models::{BlockNumberAddress, StoredBlockBodyIndices},
    };
    use reth_ethereum_primitives::Block;
    use reth_primitives_traits::SealedBlock;
    use reth_provider::providers::StaticFileWriter;
    use reth_testing_utils::generators::{
        self, random_block_range, random_contract_account_range, BlockRangeParams,
    };
    use std::collections::BTreeMap;

    stage_test_suite_ext!(StorageHashingTestRunner, storage_hashing);

    /// Execute with low clean threshold so as to hash whole storage
    #[tokio::test]
    async fn execute_clean_storage_hashing() {
        let (previous_stage, stage_progress) = (500, 100);

        // Set up the runner
        let mut runner = StorageHashingTestRunner::default();

        // set low clean threshold so we hash the whole storage
        runner.set_clean_threshold(1);

        // set low commit threshold so we force each entry to be a tx.commit and make sure we don't
        // hang on one key. Seed execution inserts more than one storage entry per address.
        runner.set_commit_threshold(1);

        let mut input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        runner.seed_execution(input).expect("failed to seed execution");

        loop {
            if let Ok(result @ ExecOutput { checkpoint, done }) =
                runner.execute(input).await.unwrap()
            {
                if !done {
                    let previous_checkpoint = input
                        .checkpoint
                        .and_then(|checkpoint| checkpoint.storage_hashing_stage_checkpoint())
                        .unwrap_or_default();
                    assert_matches!(checkpoint.storage_hashing_stage_checkpoint(), Some(StorageHashingCheckpoint {
                        progress: EntitiesCheckpoint {
                            processed,
                            total,
                        },
                        ..
                    }) if processed == previous_checkpoint.progress.processed + 1 &&
                        total == runner.db.count_entries::<tables::PlainStorageState>().unwrap() as u64);

                    // Continue from checkpoint
                    input.checkpoint = Some(checkpoint);
                    continue
                }
                assert_eq!(checkpoint.block_number, previous_stage);
                assert_matches!(checkpoint.storage_hashing_stage_checkpoint(), Some(StorageHashingCheckpoint {
                        progress: EntitiesCheckpoint {
                            processed,
                            total,
                        },
                        ..
                    }) if processed == total &&
                        total == runner.db.count_entries::<tables::PlainStorageState>().unwrap() as u64);

                // Validate the stage execution
                assert!(
                    runner.validate_execution(input, Some(result)).is_ok(),
                    "execution validation"
                );

                break
            }
            panic!("Failed execution");
        }
    }

    /// Hashes random plain storage of one contract per entry of `slots_per_contract`, with that
    /// many slots, from genesis with an ETL buffer of `etl_file_size` bytes, and checks that
    /// `HashedStorages` holds exactly the plain storage under hashed addresses and slots.
    fn assert_clean_storage_hashing(slots_per_contract: &[usize], etl_file_size: usize) {
        use reth_provider::DatabaseProviderFactory;

        let db = TestStageDB::default();
        let mut rng = generators::rng();
        let mut storage = BTreeMap::<Address, BTreeMap<B256, U256>>::new();
        for &slots in slots_per_contract {
            let contract = storage.entry(Address::random()).or_default();
            while contract.len() < slots {
                // Values of every length, so their compact encodings differ in size.
                let mut value: [u8; 32] = rng.random();
                value[..rng.random_range(0..32)].fill(0);
                contract.insert(B256::random(), U256::from_be_bytes(value));
            }
        }
        db.commit(|tx| {
            for (address, slots) in &storage {
                for (&key, &value) in slots {
                    tx.put::<tables::PlainStorageState>(*address, StorageEntry { key, value })?;
                }
            }
            // A stale entry that the clean path must remove.
            tx.put::<tables::HashedStorages>(
                B256::random(),
                StorageEntry { key: B256::random(), value: U256::from(1) },
            )?;
            Ok(())
        })
        .unwrap();

        let provider = db.factory.database_provider_rw().unwrap();
        let mut stage = StorageHashingStage {
            etl_config: EtlConfig::new(None, etl_file_size),
            ..Default::default()
        };
        let output =
            stage.execute(&provider, ExecInput { target: Some(1), checkpoint: None }).unwrap();
        provider.commit().unwrap();

        let total = slots_per_contract.iter().sum::<usize>() as u64;
        assert_eq!(db.count_entries::<tables::PlainStorageState>().unwrap() as u64, total);
        assert_eq!(
            output,
            ExecOutput::done(StageCheckpoint::new(1).with_storage_hashing_stage_checkpoint(
                StorageHashingCheckpoint {
                    progress: EntitiesCheckpoint { processed: total, total },
                    ..Default::default()
                }
            ))
        );

        let mut expected = storage
            .iter()
            .flat_map(|(address, slots)| {
                let hashed_address = keccak256(address);
                slots.iter().map(move |(key, value)| (hashed_address, keccak256(key), *value))
            })
            .collect::<Vec<_>>();
        expected.sort_unstable();
        let hashed = db
            .query(|tx| {
                tx.cursor_dup_read::<tables::HashedStorages>()?
                    .walk(None)?
                    .map(|entry| entry.map(|(address, entry)| (address, entry.key, entry.value)))
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(Into::into)
            })
            .unwrap();
        assert_eq!(hashed, expected);
    }

    /// One contract whose slots span more than one batch, and many small contracts.
    fn many_contracts() -> Vec<usize> {
        std::iter::once(CLEAN_BATCH_SIZE + 3).chain((0..500).map(|i| i % 50 + 1)).collect()
    }

    #[test]
    fn execute_clean_storage_hashing_empty() {
        assert_clean_storage_hashing(&[], EtlConfig::default_file_size());
    }

    #[test]
    fn execute_clean_storage_hashing_many_contracts() {
        assert_clean_storage_hashing(&many_contracts(), EtlConfig::default_file_size());
    }

    #[test]
    fn execute_clean_storage_hashing_spills() {
        // A tiny ETL buffer spills dozens of sorted files, merged while writing the hashed table.
        assert_clean_storage_hashing(&many_contracts(), 64 * 1024);
    }

    /// Hashes the slots changed in blocks 2 to 4 and checks that `HashedStorages` holds the plain
    /// value of every changed slot, no longer holds the changed slots that are not in the plain
    /// state, and keeps the slots that did not change.
    #[test]
    fn execute_incremental_storage_hashing() {
        use reth_provider::DatabaseProviderFactory;

        let address = |i: u64| Address::from_word(keccak256(i.to_be_bytes()));
        let slot = |i: u64| keccak256((i + 1_000_000).to_be_bytes());
        // Two contracts with more changed slots than are hashed per rayon task, so tasks split
        // their slots, and a few small contracts. The last contract does not change.
        let slots_per_contract =
            [2 * HASH_CHUNK_SIZE as u64 + 7, 3 * HASH_CHUNK_SIZE as u64, 1, 5, 9];
        let unchanged_contract = slots_per_contract.len() as u64;
        let plain_value = |j: u64| (!j.is_multiple_of(4)).then(|| U256::from(j + 1));

        let db = TestStageDB::default();
        let mut expected = BTreeMap::new();
        db.commit(|tx| {
            for (contract, &num_slots) in slots_per_contract.iter().enumerate() {
                let address = address(contract as u64);
                for j in 0..num_slots {
                    if let Some(value) = plain_value(j) {
                        tx.put::<tables::PlainStorageState>(
                            address,
                            StorageEntry { key: slot(j), value },
                        )?;
                    }
                    // The hashed state before the changes holds every third slot, some of them
                    // with the value they still have.
                    if j.is_multiple_of(3) {
                        let value = U256::from(j % 2 + j);
                        let key = (keccak256(address), keccak256(slot(j)));
                        tx.put::<tables::HashedStorages>(
                            key.0,
                            StorageEntry { key: key.1, value },
                        )?;
                        expected.insert(key, value);
                    }
                    let entry = StorageEntry { key: slot(j), value: U256::ZERO };
                    tx.put::<tables::StorageChangeSets>(
                        BlockNumberAddress((2 + j % 2, address)),
                        entry,
                    )?;
                    // Some slots change again in a later block.
                    if j.is_multiple_of(5) {
                        tx.put::<tables::StorageChangeSets>(
                            BlockNumberAddress((4, address)),
                            entry,
                        )?;
                    }
                }
            }
            let address = address(unchanged_contract);
            let entry = StorageEntry { key: keccak256(slot(0)), value: U256::from(1) };
            tx.put::<tables::HashedStorages>(keccak256(address), entry)?;
            expected.insert((keccak256(address), entry.key), entry.value);
            Ok(())
        })
        .unwrap();
        for (contract, &num_slots) in slots_per_contract.iter().enumerate() {
            let hashed_address = keccak256(address(contract as u64));
            for j in 0..num_slots {
                let key = (hashed_address, keccak256(slot(j)));
                match plain_value(j) {
                    Some(value) => expected.insert(key, value),
                    None => expected.remove(&key),
                };
            }
        }

        let provider = db.factory.database_provider_rw().unwrap();
        let output = StorageHashingStage::default()
            .execute(
                &provider,
                ExecInput { target: Some(4), checkpoint: Some(StageCheckpoint::new(1)) },
            )
            .unwrap();
        provider.commit().unwrap();

        let total = db.count_entries::<tables::PlainStorageState>().unwrap() as u64;
        assert_eq!(
            output,
            ExecOutput::done(StageCheckpoint::new(4).with_storage_hashing_stage_checkpoint(
                StorageHashingCheckpoint {
                    progress: EntitiesCheckpoint { processed: expected.len() as u64, total },
                    ..Default::default()
                }
            ))
        );
        let hashed = db
            .query(|tx| {
                Ok(tx
                    .cursor_dup_read::<tables::HashedStorages>()?
                    .walk(None)?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        let expected = expected
            .into_iter()
            .map(|((hashed_address, key), value)| (hashed_address, StorageEntry { key, value }))
            .collect::<Vec<_>>();
        assert_eq!(hashed, expected);
    }

    struct StorageHashingTestRunner {
        db: TestStageDB,
        commit_threshold: u64,
        clean_threshold: u64,
        commit_entries: u64,
        etl_config: EtlConfig,
    }

    impl Default for StorageHashingTestRunner {
        fn default() -> Self {
            Self {
                db: TestStageDB::default(),
                commit_threshold: 1000,
                clean_threshold: 1000,
                commit_entries: u64::MAX,
                etl_config: EtlConfig::default(),
            }
        }
    }

    impl StageTestRunner for StorageHashingTestRunner {
        type S = StorageHashingStage;

        fn db(&self) -> &TestStageDB {
            &self.db
        }

        fn stage(&self) -> Self::S {
            Self::S {
                commit_threshold: self.commit_threshold,
                clean_threshold: self.clean_threshold,
                commit_entries: self.commit_entries,
                etl_config: self.etl_config.clone(),
            }
        }
    }

    impl ExecuteStageTestRunner for StorageHashingTestRunner {
        type Seed = Vec<SealedBlock<Block>>;

        fn seed_execution(&mut self, input: ExecInput) -> Result<Self::Seed, TestRunnerError> {
            let stage_progress = input.next_block();
            let end = input.target();
            let mut rng = generators::rng();

            let n_accounts = 31;
            let mut accounts = random_contract_account_range(&mut rng, &mut (0..n_accounts));

            let blocks = random_block_range(
                &mut rng,
                stage_progress..=end,
                BlockRangeParams { parent: Some(B256::ZERO), tx_count: 0..3, ..Default::default() },
            );

            self.db.insert_headers(blocks.iter().map(|block| block.sealed_header()))?;
            let mut tx_hash_numbers = Vec::new();

            let iter = blocks.iter();
            let mut next_tx_num = 0;
            let mut first_tx_num = next_tx_num;
            for progress in iter {
                // Insert last progress data
                let block_number = progress.number;
                self.db.commit(|tx| {
                    progress.body().transactions.iter().try_for_each(
                        |transaction| -> Result<(), reth_db::DatabaseError> {
                            tx_hash_numbers.push((*transaction.tx_hash(), next_tx_num));
                            tx.put::<tables::Transactions>(next_tx_num, transaction.clone())?;

                            let (addr, _) = accounts
                                .get_mut((rng.random::<u64>() % n_accounts) as usize)
                                .unwrap();

                            for _ in 0..2 {
                                let new_entry = StorageEntry {
                                    key: keccak256([rng.random::<u8>()]),
                                    value: U256::from(rng.random::<u8>() % 30 + 1),
                                };
                                self.insert_storage_entry(
                                    tx,
                                    (block_number, *addr).into(),
                                    new_entry,
                                    progress.number == stage_progress,
                                )?;
                            }

                            next_tx_num += 1;
                            Ok(())
                        },
                    )?;

                    // Randomize rewards
                    let has_reward: bool = rng.random();
                    if has_reward {
                        self.insert_storage_entry(
                            tx,
                            (block_number, Address::random()).into(),
                            StorageEntry {
                                key: keccak256("mining"),
                                value: U256::from(rng.random::<u32>()),
                            },
                            progress.number == stage_progress,
                        )?;
                    }

                    let body = StoredBlockBodyIndices {
                        first_tx_num,
                        tx_count: progress.transaction_count() as u64,
                    };

                    first_tx_num = next_tx_num;

                    tx.put::<tables::BlockBodyIndices>(progress.number, body)?;
                    Ok(())
                })?;
            }
            self.db.insert_tx_hash_numbers(tx_hash_numbers)?;

            Ok(blocks)
        }

        fn validate_execution(
            &self,
            input: ExecInput,
            output: Option<ExecOutput>,
        ) -> Result<(), TestRunnerError> {
            if let Some(output) = output {
                let start_block = input.checkpoint().block_number + 1;
                let end_block = output.checkpoint.block_number;
                if start_block > end_block {
                    return Ok(())
                }
            }
            self.check_hashed_storage()
        }
    }

    impl UnwindStageTestRunner for StorageHashingTestRunner {
        fn validate_unwind(&self, input: UnwindInput) -> Result<(), TestRunnerError> {
            self.unwind_storage(input)?;
            self.check_hashed_storage()
        }
    }

    impl StorageHashingTestRunner {
        fn set_clean_threshold(&mut self, threshold: u64) {
            self.clean_threshold = threshold;
        }

        fn set_commit_threshold(&mut self, threshold: u64) {
            self.commit_threshold = threshold;
        }

        fn check_hashed_storage(&self) -> Result<(), TestRunnerError> {
            self.db
                .query(|tx| {
                    let mut storage_cursor = tx.cursor_dup_read::<tables::PlainStorageState>()?;
                    let mut hashed_storage_cursor =
                        tx.cursor_dup_read::<tables::HashedStorages>()?;

                    let mut expected = 0;

                    while let Some((address, entry)) = storage_cursor.next()? {
                        let key = keccak256(entry.key);
                        let got =
                            hashed_storage_cursor.seek_by_key_subkey(keccak256(address), key)?;
                        assert_eq!(
                            got,
                            Some(StorageEntry { key, ..entry }),
                            "{expected}: {address:?}"
                        );
                        expected += 1;
                    }
                    let count = tx.cursor_dup_read::<tables::HashedStorages>()?.walk(None)?.count();

                    assert_eq!(count, expected);
                    Ok(())
                })
                .map_err(|e| e.into())
        }

        fn insert_storage_entry<TX: DbTxMut>(
            &self,
            tx: &TX,
            bn_address: BlockNumberAddress,
            entry: StorageEntry,
            hash: bool,
        ) -> Result<(), reth_db::DatabaseError> {
            let mut storage_cursor = tx.cursor_dup_write::<tables::PlainStorageState>()?;
            let prev_entry =
                match storage_cursor.seek_by_key_subkey(bn_address.address(), entry.key)? {
                    Some(e) if e.key == entry.key => {
                        tx.delete::<tables::PlainStorageState>(bn_address.address(), Some(e))
                            .expect("failed to delete entry");
                        e
                    }
                    _ => StorageEntry { key: entry.key, value: U256::ZERO },
                };
            tx.put::<tables::PlainStorageState>(bn_address.address(), entry)?;

            if hash {
                let hashed_address = keccak256(bn_address.address());
                let hashed_entry = StorageEntry { key: keccak256(entry.key), value: entry.value };

                if let Some(e) = tx
                    .cursor_dup_write::<tables::HashedStorages>()?
                    .seek_by_key_subkey(hashed_address, hashed_entry.key)?
                    .filter(|e| e.key == hashed_entry.key)
                {
                    tx.delete::<tables::HashedStorages>(hashed_address, Some(e))
                        .expect("failed to delete entry");
                }

                tx.put::<tables::HashedStorages>(hashed_address, hashed_entry)?;
            }

            tx.put::<tables::StorageChangeSets>(bn_address, prev_entry)?;
            Ok(())
        }

        fn unwind_storage(&self, input: UnwindInput) -> Result<(), TestRunnerError> {
            tracing::debug!("unwinding storage...");
            let target_block = input.unwind_to;
            self.db.commit(|tx| {
                let mut storage_cursor = tx.cursor_dup_write::<tables::PlainStorageState>()?;
                let mut changeset_cursor = tx.cursor_dup_read::<tables::StorageChangeSets>()?;

                let mut rev_changeset_walker = changeset_cursor.walk_back(None)?;

                while let Some((bn_address, entry)) = rev_changeset_walker.next().transpose()? {
                    if bn_address.block_number() < target_block {
                        break
                    }

                    if storage_cursor
                        .seek_by_key_subkey(bn_address.address(), entry.key)?
                        .is_some_and(|e| e.key == entry.key)
                    {
                        storage_cursor.delete_current()?;
                    }

                    if !entry.value.is_zero() {
                        storage_cursor.upsert(bn_address.address(), &entry)?;
                    }
                }
                Ok(())
            })?;
            Ok(())
        }
    }
}
