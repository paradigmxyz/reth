use alloy_primitives::{keccak256, Address, B256};
use reth_concurrency::sync::rayon::{self, prelude::*};
use reth_config::config::{EtlConfig, HashingConfig};
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW},
    table::Table,
    tables,
    transaction::{DbTx, DbTxMut},
    RawValue, Tables,
};
use reth_etl::Collector;
use reth_primitives_traits::Account;
use reth_provider::{DBProvider, HashingWriter, StatsReader, StorageSettingsCache};
use reth_stages_api::{
    AccountHashingCheckpoint, BlockRangeOutput, EntitiesCheckpoint, ExecInput, ExecOutput, Stage,
    StageCheckpoint, StageError, StageId, UnwindInput, UnwindOutput,
};
use reth_storage_errors::provider::ProviderResult;
use std::{
    fmt::Debug,
    marker::PhantomData,
    ops::{Range, RangeInclusive},
};
use tracing::*;

/// Number of plain accounts read per batch when hashing all accounts.
///
/// At most three batches are in memory at once: one being read, one being hashed and one being
/// inserted into the ETL collector.
const CLEAN_BATCH_SIZE: usize = 16 * 1024;

/// Number of addresses hashed per rayon task.
const HASH_CHUNK_SIZE: usize = 1024;

/// A view of the non-`DUPSORT` table `T` whose values are read and written compressed, so that the
/// clean path copies accounts from `PlainAccountState` to `HashedAccounts` without decompressing
/// and compressing them.
#[derive(Debug)]
struct CompressedValues<T>(PhantomData<T>);

impl<T: Table> Table for CompressedValues<T> {
    const NAME: &'static str = T::NAME;
    const DUPSORT: bool = false;
    const TABLE: Option<Tables> = T::TABLE;

    type Key = T::Key;
    type Value = RawValue<T::Value>;
}

/// Account hashing stage hashes plain account.
/// This is preparation before generating intermediate hashes and calculating Merkle tree root.
#[derive(Clone, Debug)]
pub struct AccountHashingStage {
    /// The threshold (in number of blocks) for switching between incremental
    /// hashing and full storage hashing.
    pub clean_threshold: u64,
    /// The maximum number of accounts to process before committing during unwind.
    pub commit_threshold: u64,
    /// The maximum number of changeset entries to process before committing. The stage commits
    /// after either `commit_threshold` blocks or `commit_entries` entries, whichever comes first.
    pub commit_entries: u64,
    /// ETL configuration
    pub etl_config: EtlConfig,
}

impl AccountHashingStage {
    /// Create new instance of [`AccountHashingStage`].
    pub const fn new(config: HashingConfig, etl_config: EtlConfig) -> Self {
        Self {
            clean_threshold: config.clean_threshold,
            commit_threshold: config.commit_threshold,
            commit_entries: config.commit_entries,
            etl_config,
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl AccountHashingStage {
    /// Initializes the `PlainAccountState` table with `num_accounts` having some random state
    /// at the target block, with `txs_range` transactions in each block.
    ///
    /// Proceeds to go to the `BlockTransitionIndex` end, go back `transitions` and change the
    /// account state in the `AccountChangeSets` table.
    pub fn seed<Tx: DbTx + DbTxMut + 'static, N: reth_provider::providers::ProviderNodeTypes>(
        provider: &reth_provider::DatabaseProvider<Tx, N>,
        opts: SeedOpts,
    ) -> Result<Vec<(alloy_primitives::Address, Account)>, StageError>
    where
        N::Primitives: reth_primitives_traits::NodePrimitives<
            Block = reth_ethereum_primitives::Block,
            BlockHeader = reth_primitives_traits::Header,
        >,
    {
        use alloy_primitives::U256;
        use reth_db_api::models::AccountBeforeTx;
        use reth_provider::{BlockWriter, StaticFileProviderFactory, StaticFileWriter};
        use reth_testing_utils::{
            generators,
            generators::{random_block_range, random_eoa_accounts, BlockRangeParams},
        };

        let mut rng = generators::rng();

        let blocks = random_block_range(
            &mut rng,
            opts.blocks.clone(),
            BlockRangeParams { parent: Some(B256::ZERO), tx_count: opts.txs, ..Default::default() },
        );

        for block in blocks {
            provider.insert_block(&block.try_recover().unwrap()).unwrap();
        }
        provider
            .static_file_provider()
            .latest_writer(reth_static_file_types::StaticFileSegment::Headers)
            .unwrap()
            .commit()
            .unwrap();
        let mut accounts = random_eoa_accounts(&mut rng, opts.accounts);
        {
            // Account State generator
            let mut account_cursor =
                provider.tx_ref().cursor_write::<tables::PlainAccountState>()?;
            accounts.sort_by_key(|a| a.0);
            for (addr, acc) in &accounts {
                account_cursor.append(*addr, acc)?;
            }

            let mut acc_changeset_cursor =
                provider.tx_ref().cursor_write::<tables::AccountChangeSets>()?;
            for (t, (addr, acc)) in opts.blocks.zip(&accounts) {
                let Account { nonce, balance, .. } = acc;
                let prev_acc = Account {
                    nonce: nonce - 1,
                    balance: balance - U256::ONE,
                    ..Default::default()
                };
                let acc_before_tx = AccountBeforeTx { address: *addr, info: Some(prev_acc) };
                acc_changeset_cursor.append(t, &acc_before_tx)?;
            }
        }

        Ok(accounts)
    }
}

impl Default for AccountHashingStage {
    fn default() -> Self {
        Self {
            clean_threshold: 500_000,
            commit_threshold: 100_000,
            commit_entries: 30_000_000,
            etl_config: EtlConfig::default(),
        }
    }
}

impl<Provider> Stage<Provider> for AccountHashingStage
where
    Provider: DBProvider<Tx: DbTxMut> + HashingWriter + StatsReader + StorageSettingsCache,
{
    /// Return the id of the stage
    fn id(&self) -> StageId {
        StageId::AccountHashing
    }

    /// Execute the stage.
    ///
    /// When `use_hashed_state` is enabled, this stage is a no-op because the execution stage
    /// writes directly to `HashedAccounts`. Otherwise, it hashes plain state to populate hashed
    /// tables.
    fn execute(&mut self, provider: &Provider, input: ExecInput) -> Result<ExecOutput, StageError> {
        if input.target_reached() {
            return Ok(ExecOutput::done(input.checkpoint()))
        }

        // If using hashed state as canonical, execution already writes to `HashedAccounts`,
        // so this stage becomes a no-op.
        if provider.cached_storage_settings().use_hashed_state() {
            return Ok(ExecOutput::done(input.checkpoint().with_block_number(input.target())));
        }

        // Use the total remaining range to decide clean vs incremental.
        let total_range = input.target() - input.checkpoint().block_number;
        let from_block = input.next_block();

        if total_range > self.clean_threshold || from_block == 1 {
            // if there are more blocks than threshold it is faster to go over Plain state and
            // hash all accounts otherwise take changesets aggregate the sets and apply
            // hashing to HashedAccounts table. Also, if we start from genesis, we need to
            // hash from scratch, as genesis accounts are not in changeset.
            let tx = provider.tx_ref();

            // clear table, load all accounts and hash them
            tx.clear::<tables::HashedAccounts>()?;

            let mut accounts_cursor =
                tx.cursor_read::<CompressedValues<tables::PlainAccountState>>()?;
            let mut collector =
                Collector::new(self.etl_config.file_size, self.etl_config.dir.clone());
            collect_hashed_accounts(&mut accounts_cursor, &mut collector)?;
            info!(target: "sync::stages::hashing_account", "Hashed {} entries", collector.len());

            let mut hashed_account_cursor =
                tx.cursor_write::<CompressedValues<tables::HashedAccounts>>()?;

            let total_hashes = collector.len();
            let interval = (total_hashes / 10).max(1);
            let mut index = 0usize;
            // Reused for every account, so that appending doesn't allocate.
            let mut value = Vec::new();
            collector.for_each_sorted(|hashed_address, account| -> Result<(), StageError> {
                if index > 0 && index.is_multiple_of(interval) {
                    info!(
                        target: "sync::stages::hashing_account",
                        progress = %format_args!("{:.2}%", (index as f64 / total_hashes as f64) * 100.0),
                        "Inserting hashes"
                    );
                }
                index += 1;

                value.clear();
                value.extend_from_slice(account);
                let account = RawValue::from_vec(std::mem::take(&mut value));
                hashed_account_cursor.append(B256::from_slice(hashed_address), &account)?;
                value = account.into_value();
                Ok(())
            })?;

            let checkpoint = StageCheckpoint::new(input.target())
                .with_account_hashing_stage_checkpoint(AccountHashingCheckpoint {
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

            let tx = provider.tx_ref();
            let mut changeset_cursor = tx.cursor_read::<tables::AccountChangeSets>()?;
            let mut changed = Vec::new();
            let mut total_entries = 0u64;
            let mut last_block = from_block;

            for entry in changeset_cursor.walk_range(from_block..=to_block)? {
                let (block_number, account_before) = entry?;

                // Check the entry limit only at block boundaries so we never
                // checkpoint mid-block (which would skip the remaining entries
                // for that block on the next invocation).
                if block_number != last_block && total_entries >= self.commit_entries {
                    break;
                }

                last_block = block_number;
                changed.push(account_before.address);
                total_entries += 1;
            }

            changed.par_sort_unstable();
            changed.dedup();
            hash_changed_accounts(tx, &changed)?;

            let exhausted = total_entries < self.commit_entries;
            let done = exhausted && is_final_range;
            let progress_block = if exhausted { to_block } else { last_block };

            let checkpoint = StageCheckpoint::new(progress_block)
                .with_account_hashing_stage_checkpoint(AccountHashingCheckpoint {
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
        // directly to `HashedAccounts`, but the unwind must still revert those
        // entries here because `MerkleUnwind` runs after this stage (in unwind
        // order) and needs `HashedAccounts` to reflect the target block state
        // before it can verify the state root.
        let (range, unwind_progress, _) =
            input.unwind_block_range_with_threshold(self.commit_threshold);

        provider.unwind_account_hashing_range(range)?;

        let mut stage_checkpoint =
            input.checkpoint.account_hashing_stage_checkpoint().unwrap_or_default();

        stage_checkpoint.progress = stage_checkpoint_progress(provider)?;

        Ok(UnwindOutput {
            checkpoint: StageCheckpoint::new(unwind_progress)
                .with_account_hashing_stage_checkpoint(stage_checkpoint),
        })
    }
}

/// Writes the plain state of every address in `addresses`, which must be sorted and unique, to
/// `HashedAccounts`, and removes the accounts that are not in the plain state.
///
/// The rayon pool hashes the addresses and sorts them by hash while this thread reads their plain
/// state, so hashing overlaps the database reads. The database is only accessed from this thread.
fn hash_changed_accounts<TX: DbTx + DbTxMut>(
    tx: &TX,
    addresses: &[Address],
) -> Result<(), StageError> {
    let hash = || {
        let mut hashed = addresses
            .par_iter()
            .enumerate()
            .with_min_len(HASH_CHUNK_SIZE)
            .map(|(index, address)| (keccak256(address), index))
            .collect::<Vec<_>>();
        // Addresses are unique, so an unstable sort is deterministic.
        hashed.par_sort_unstable();
        hashed
    };
    let mut plain_accounts = tx.cursor_read::<tables::PlainAccountState>()?;
    let mut read = || {
        addresses
            .iter()
            .map(|address| Ok(plain_accounts.seek_exact(*address)?.map(|(_, account)| account)))
            .collect::<Result<Vec<_>, StageError>>()
    };
    let (hashed, accounts) = if addresses.len() < HASH_CHUNK_SIZE {
        // Hashing less than one task's worth of addresses is cheaper than waking the rayon pool,
        // such as for the changes of a single block.
        (hash(), read()?)
    } else {
        let mut hashed = Vec::new();
        let accounts = rayon::in_place_scope(|scope| {
            scope.spawn(|_| hashed = hash());
            read()
        })?;
        (hashed, accounts)
    };

    let mut hashed_accounts = tx.cursor_write::<tables::HashedAccounts>()?;
    for (hashed_address, index) in hashed {
        if let Some(account) = &accounts[index] {
            hashed_accounts.upsert(hashed_address, account)?;
        } else if hashed_accounts.seek_exact(hashed_address)?.is_some() {
            hashed_accounts.delete_current()?;
        }
    }
    Ok(())
}

/// A batch of plain accounts and the hashes of their addresses.
#[derive(Default)]
struct AccountBatch {
    /// `PlainAccountState` entries with compressed accounts, in table order.
    accounts: Vec<(Address, RawValue<Account>)>,
    /// `keccak256` of each address in `accounts`, filled by [`Self::hash`].
    hashes: Vec<B256>,
}

impl AccountBatch {
    /// Replaces the batch with the next [`CLEAN_BATCH_SIZE`] entries of `walker`.
    fn read<I, E>(&mut self, walker: &mut I) -> Result<(), StageError>
    where
        I: Iterator<Item = Result<(Address, RawValue<Account>), E>>,
        StageError: From<E>,
    {
        self.accounts.clear();
        for entry in walker.take(CLEAN_BATCH_SIZE) {
            self.accounts.push(entry?);
        }
        Ok(())
    }

    /// Hashes the addresses of the batch on the rayon pool.
    fn hash(&mut self) {
        self.hashes.resize(self.accounts.len(), B256::ZERO);
        self.accounts
            .par_chunks(HASH_CHUNK_SIZE)
            .zip(self.hashes.par_chunks_mut(HASH_CHUNK_SIZE))
            .for_each(|(accounts, hashes)| {
                for ((address, _), hash) in accounts.iter().zip(hashes) {
                    *hash = keccak256(address);
                }
            });
    }

    /// Moves the hashed accounts of the batch into `collector`, leaving the batch empty.
    fn insert_into(
        &mut self,
        collector: &mut Collector<B256, RawValue<Account>>,
    ) -> Result<(), StageError> {
        for (hash, (_, account)) in self.hashes.iter().zip(self.accounts.drain(..)) {
            collector.insert(*hash, account)?;
        }
        Ok(())
    }
}

/// Hashes every address in `PlainAccountState` and inserts it into `collector` with its compressed
/// account.
///
/// Accounts are read in batches of [`CLEAN_BATCH_SIZE`]. While the rayon pool hashes one batch,
/// this thread inserts the previous batch into `collector` and reads the next one, so reading,
/// hashing and inserting overlap. The database is only accessed from this thread.
fn collect_hashed_accounts<C>(
    cursor: &mut C,
    collector: &mut Collector<B256, RawValue<Account>>,
) -> Result<(), StageError>
where
    C: DbCursorRO<CompressedValues<tables::PlainAccountState>>,
{
    let mut walker = cursor.walk(None)?.fuse();
    let [mut hashed, mut current, mut next] = std::array::from_fn(|_| AccountBatch::default());
    current.read(&mut walker)?;
    while !current.accounts.is_empty() || !hashed.accounts.is_empty() {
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

// TODO: Rewrite this
/// `SeedOpts` provides configuration parameters for calling `AccountHashingStage::seed`
/// in unit tests or benchmarks to generate an initial database state for running the
/// stage.
///
/// In order to check the "full hashing" mode of the stage you want to generate more
/// transitions than `AccountHashingStage.clean_threshold`. This requires:
/// 1. Creating enough blocks so there's enough transactions to generate the required transition
///    keys in the `BlockTransitionIndex` (which depends on the `TxTransitionIndex` internally)
/// 2. Setting `blocks.len() > clean_threshold` so that there's enough diffs to actually take the
///    2nd codepath
#[derive(Clone, Debug)]
pub struct SeedOpts {
    /// The range of blocks to be generated
    pub blocks: RangeInclusive<u64>,
    /// The number of accounts to be generated
    pub accounts: usize,
    /// The range of transactions to be generated per block.
    pub txs: Range<u8>,
}

fn stage_checkpoint_progress(provider: &impl StatsReader) -> ProviderResult<EntitiesCheckpoint> {
    Ok(EntitiesCheckpoint {
        processed: provider.count_entries::<tables::HashedAccounts>()? as u64,
        total: provider.count_entries::<tables::PlainAccountState>()? as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        stage_test_suite_ext, ExecuteStageTestRunner, StageTestRunner, TestRunnerError,
        UnwindStageTestRunner,
    };
    use alloy_primitives::U256;
    use assert_matches::assert_matches;
    use reth_db_api::RawTable;
    use reth_primitives_traits::Account;
    use reth_provider::providers::StaticFileWriter;
    use reth_stages_api::StageUnitCheckpoint;
    use test_utils::*;

    stage_test_suite_ext!(AccountHashingTestRunner, account_hashing);

    #[tokio::test]
    async fn execute_clean_account_hashing() {
        let (previous_stage, stage_progress) = (20, 10);
        // Set up the runner
        let mut runner = AccountHashingTestRunner::default();
        runner.set_clean_threshold(1);

        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(stage_progress)),
        };

        runner.seed_execution(input).expect("failed to seed execution");

        let rx = runner.execute(input);
        let result = rx.await.unwrap();

        assert_matches!(
            result,
            Ok(ExecOutput {
                checkpoint: StageCheckpoint {
                    block_number,
                    stage_checkpoint: Some(StageUnitCheckpoint::Account(AccountHashingCheckpoint {
                        progress: EntitiesCheckpoint {
                            processed,
                            total,
                        },
                        ..
                    })),
                },
                done: true,
            }) if block_number == previous_stage &&
                processed == total &&
                total == runner.db.count_entries::<tables::PlainAccountState>().unwrap() as u64
        );

        // Validate the stage execution
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "execution validation");
    }

    /// Hashes `num_accounts` random plain accounts, half of them contracts, from genesis with an
    /// ETL buffer of `etl_file_size` bytes, and checks that `HashedAccounts` holds exactly the
    /// plain accounts under their hashed addresses, with byte-identical values.
    fn assert_clean_account_hashing(num_accounts: usize, etl_file_size: usize) {
        use crate::test_utils::TestStageDB;
        use reth_provider::DatabaseProviderFactory;
        use reth_testing_utils::generators::{
            self, random_contract_account_range, random_eoa_accounts,
        };

        let db = TestStageDB::default();
        let mut rng = generators::rng();
        let mut accounts = random_eoa_accounts(&mut rng, num_accounts / 2);
        accounts.extend(random_contract_account_range(
            &mut rng,
            &mut (0..(num_accounts - num_accounts / 2) as u64),
        ));
        db.commit(|tx| {
            for (address, account) in &accounts {
                // Account is not Copy with every feature combination.
                #[allow(clippy::clone_on_copy)]
                tx.put::<tables::PlainAccountState>(*address, account.clone())?;
            }
            // A stale entry that the clean path must remove.
            tx.put::<tables::HashedAccounts>(B256::random(), Account::default())?;
            Ok(())
        })
        .unwrap();

        let provider = db.factory.database_provider_rw().unwrap();
        let mut stage = AccountHashingStage {
            etl_config: EtlConfig::new(None, etl_file_size),
            ..Default::default()
        };
        let output =
            stage.execute(&provider, ExecInput { target: Some(1), checkpoint: None }).unwrap();
        provider.commit().unwrap();

        let total = db.count_entries::<tables::PlainAccountState>().unwrap() as u64;
        assert_eq!(total, num_accounts as u64);
        assert_eq!(
            output,
            ExecOutput::done(StageCheckpoint::new(1).with_account_hashing_stage_checkpoint(
                AccountHashingCheckpoint {
                    progress: EntitiesCheckpoint { processed: total, total },
                    ..Default::default()
                }
            ))
        );

        let (mut expected, hashed) = db
            .query(|tx| {
                let expected = tx
                    .cursor_read::<RawTable<tables::PlainAccountState>>()?
                    .walk(None)?
                    .map(|entry| {
                        entry.map(|(address, account)| {
                            (keccak256(address.raw_key()), account.into_value())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let hashed = tx
                    .cursor_read::<RawTable<tables::HashedAccounts>>()?
                    .walk(None)?
                    .map(|entry| {
                        entry.map(|(key, account)| {
                            (B256::from_slice(key.raw_key()), account.into_value())
                        })
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                Ok((expected, hashed))
            })
            .unwrap();
        expected.sort_unstable();
        assert_eq!(hashed, expected);
    }

    #[test]
    fn execute_clean_account_hashing_empty() {
        assert_clean_account_hashing(0, EtlConfig::default_file_size());
    }

    #[test]
    fn execute_clean_account_hashing_many_batches() {
        assert_clean_account_hashing(2 * CLEAN_BATCH_SIZE + 123, EtlConfig::default_file_size());
    }

    #[test]
    fn execute_clean_account_hashing_spills() {
        // A tiny ETL buffer spills dozens of sorted files, merged while writing the hashed table.
        assert_clean_account_hashing(2 * CLEAN_BATCH_SIZE + 123, 64 * 1024);
    }

    /// Hashes the accounts changed in blocks 2 to 4 and checks that `HashedAccounts` holds the
    /// plain state of every changed account, no longer holds the changed accounts that are not in
    /// the plain state, and keeps the accounts that did not change.
    #[test]
    fn execute_incremental_account_hashing() {
        use crate::test_utils::TestStageDB;
        use reth_db_api::models::AccountBeforeTx;
        use reth_provider::DatabaseProviderFactory;
        use std::collections::BTreeMap;

        let address = |i: u64| Address::from_word(keccak256(i.to_be_bytes()));
        let account = |nonce: u64| Account { nonce, ..Default::default() };
        // More changed accounts than are hashed per rayon task.
        let num_changed = 3 * HASH_CHUNK_SIZE as u64 + 5;
        let in_plain_state = |i: u64| !i.is_multiple_of(5);

        let db = TestStageDB::default();
        let mut expected = BTreeMap::new();
        db.commit(|tx| {
            for i in 0..num_changed + 10 {
                if in_plain_state(i) {
                    tx.put::<tables::PlainAccountState>(address(i), account(i + 1))?;
                }
                // The hashed state before the changes holds every other account.
                if i.is_multiple_of(2) {
                    tx.put::<tables::HashedAccounts>(keccak256(address(i)), account(0))?;
                    expected.insert(keccak256(address(i)), account(0));
                }
            }
            for i in 0..num_changed {
                let info = Some(account(0));
                tx.put::<tables::AccountChangeSets>(
                    2 + i % 2,
                    AccountBeforeTx { address: address(i), info },
                )?;
                // Some accounts change again in a later block.
                if i.is_multiple_of(7) {
                    let info = Some(account(0));
                    tx.put::<tables::AccountChangeSets>(
                        4,
                        AccountBeforeTx { address: address(i), info },
                    )?;
                }
            }
            Ok(())
        })
        .unwrap();
        for i in 0..num_changed {
            if in_plain_state(i) {
                expected.insert(keccak256(address(i)), account(i + 1));
            } else {
                expected.remove(&keccak256(address(i)));
            }
        }

        let provider = db.factory.database_provider_rw().unwrap();
        let output = AccountHashingStage::default()
            .execute(
                &provider,
                ExecInput { target: Some(4), checkpoint: Some(StageCheckpoint::new(1)) },
            )
            .unwrap();
        provider.commit().unwrap();

        let total = db.count_entries::<tables::PlainAccountState>().unwrap() as u64;
        assert_eq!(
            output,
            ExecOutput::done(StageCheckpoint::new(4).with_account_hashing_stage_checkpoint(
                AccountHashingCheckpoint {
                    progress: EntitiesCheckpoint { processed: expected.len() as u64, total },
                    ..Default::default()
                }
            ))
        );
        let hashed = db
            .query(|tx| {
                Ok(tx
                    .cursor_read::<tables::HashedAccounts>()?
                    .walk(None)?
                    .collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        assert_eq!(hashed, expected.into_iter().collect::<Vec<_>>());
    }

    mod test_utils {
        use super::*;
        use crate::test_utils::TestStageDB;
        use alloy_primitives::Address;
        use reth_provider::DatabaseProviderFactory;

        pub(crate) struct AccountHashingTestRunner {
            pub(crate) db: TestStageDB,
            commit_threshold: u64,
            clean_threshold: u64,
            commit_entries: u64,
            etl_config: EtlConfig,
        }

        impl AccountHashingTestRunner {
            pub(crate) fn set_clean_threshold(&mut self, threshold: u64) {
                self.clean_threshold = threshold;
            }

            #[expect(dead_code)]
            pub(crate) fn set_commit_threshold(&mut self, threshold: u64) {
                self.commit_threshold = threshold;
            }

            /// Iterates over `PlainAccount` table and checks that the accounts match the ones
            /// in the `HashedAccounts` table
            pub(crate) fn check_hashed_accounts(&self) -> Result<(), TestRunnerError> {
                self.db.query(|tx| {
                    let mut acc_cursor = tx.cursor_read::<tables::PlainAccountState>()?;
                    let mut hashed_acc_cursor = tx.cursor_read::<tables::HashedAccounts>()?;

                    while let Some((address, account)) = acc_cursor.next()? {
                        let hashed_addr = keccak256(address);
                        if let Some((_, acc)) = hashed_acc_cursor.seek_exact(hashed_addr)? {
                            assert_eq!(acc, account)
                        }
                    }
                    Ok(())
                })?;

                Ok(())
            }

            /// Same as `check_hashed_accounts`, only that checks with the old account state,
            /// namely, the same account with nonce - 1 and balance - 1.
            pub(crate) fn check_old_hashed_accounts(&self) -> Result<(), TestRunnerError> {
                self.db.query(|tx| {
                    let mut acc_cursor = tx.cursor_read::<tables::PlainAccountState>()?;
                    let mut hashed_acc_cursor = tx.cursor_read::<tables::HashedAccounts>()?;

                    while let Some((address, account)) = acc_cursor.next()? {
                        let Account { nonce, balance, .. } = account;
                        let old_acc = Account {
                            nonce: nonce - 1,
                            balance: balance - U256::ONE,
                            ..Default::default()
                        };
                        let hashed_addr = keccak256(address);
                        if let Some((_, acc)) = hashed_acc_cursor.seek_exact(hashed_addr)? {
                            assert_eq!(acc, old_acc)
                        }
                    }
                    Ok(())
                })?;

                Ok(())
            }
        }

        impl Default for AccountHashingTestRunner {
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

        impl StageTestRunner for AccountHashingTestRunner {
            type S = AccountHashingStage;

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

        impl ExecuteStageTestRunner for AccountHashingTestRunner {
            type Seed = Vec<(Address, Account)>;

            fn seed_execution(&mut self, input: ExecInput) -> Result<Self::Seed, TestRunnerError> {
                let provider = self.db.factory.database_provider_rw()?;
                let res = Ok(AccountHashingStage::seed(
                    &provider,
                    SeedOpts { blocks: 0..=input.target(), accounts: 10, txs: 0..3 },
                )
                .unwrap());
                provider.commit().expect("failed to commit");
                res
            }

            fn validate_execution(
                &self,
                input: ExecInput,
                output: Option<ExecOutput>,
            ) -> Result<(), TestRunnerError> {
                if let Some(output) = output {
                    let start_block = input.next_block();
                    let end_block = output.checkpoint.block_number;
                    if start_block > end_block {
                        return Ok(())
                    }
                }
                self.check_hashed_accounts()
            }
        }

        impl UnwindStageTestRunner for AccountHashingTestRunner {
            fn validate_unwind(&self, _input: UnwindInput) -> Result<(), TestRunnerError> {
                self.check_old_hashed_accounts()
            }
        }
    }
}
