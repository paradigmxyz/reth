//! Reth genesis initialization utility functions.

use alloy_consensus::BlockHeader;
use alloy_genesis::GenesisAccount;
use alloy_primitives::{
    keccak256,
    map::{AddressMap, B256Map, B256Set, HashMap},
    Address, Bytes, B256, U256,
};
use reth_chainspec::EthChainSpec;
use reth_codecs::Compact;
use reth_config::config::EtlConfig;
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW, DbDupCursorRO, DbDupCursorRW},
    models::{
        integer_list::IntegerListError, storage_sharded_key::StorageShardedKey, AccountBeforeTx,
        BlockNumberAddress, IntegerList, ShardedKey,
    },
    table::DupSort,
    tables,
    transaction::{DbTx, DbTxMut},
    DatabaseError,
};
use reth_etl::Collector;
use reth_execution_errors::StateRootError;
use reth_primitives_traits::{
    Account, Bytecode, GotExpected, NodePrimitives, SealedHeader, StorageEntry,
};
use reth_provider::{
    errors::provider::ProviderResult, providers::StaticFileWriter, BlockHashReader, BlockNumReader,
    BundleStateInit, ChainSpecProvider, DBProvider, DatabaseProviderFactory, ExecutionOutcome,
    HashingWriter, HeaderProvider, HistoryWriter, MetadataProvider, MetadataWriter,
    OriginalValuesKnown, ProviderError, RevertsInit, RocksDBProviderFactory, StageCheckpointReader,
    StageCheckpointWriter, StateWriteConfig, StateWriter, StaticFileProviderFactory,
    StorageSettings, StorageSettingsCache, TrieWriter,
};
use reth_stages_types::{StageCheckpoint, StageId};
use reth_static_file_types::StaticFileSegment;
use reth_trie::{
    prefix_set::TriePrefixSets, IntermediateStateRootState, StateRoot as StateRootComputer,
    StateRootProgress,
};
use reth_trie_db::DatabaseStateRoot;

type DbStateRoot<'a, TX, A> = StateRootComputer<
    reth_trie_db::DatabaseTrieCursorFactory<&'a TX, A>,
    reth_trie_db::DatabaseHashedCursorFactory<&'a TX>,
>;

use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io::BufRead};
use tracing::{debug, error, info, trace, warn};

pub use reth_provider::init::{
    insert_account_history, insert_genesis_account_history, insert_genesis_history,
    insert_genesis_storage_history, insert_history, insert_storage_history,
};

/// Default soft limit for number of bytes to read from state dump file, before inserting into
/// database.
///
/// Default is 1 GB.
pub const DEFAULT_SOFT_LIMIT_BYTE_LEN_ACCOUNTS_CHUNK: usize = 1_000_000_000;

/// Soft limit for the number of flushed updates after which to log progress summary.
const SOFT_LIMIT_COUNT_FLUSHED_UPDATES: usize = 1_000_000;

/// Max number of storage "units" (1 per account + 1 per storage slot) before committing
/// the current MDBX transaction and opening a new one. This bounds dirty page accumulation
/// and prevents OOM on large state imports.
const STORAGE_COMMIT_THRESHOLD: usize = 100_000;

/// Max number of trie updates retained before init-state state root computation commits progress.
const STATE_ROOT_COMMIT_THRESHOLD: u64 = 25_000;

/// Storage initialization error type.
#[derive(Debug, thiserror::Error, Clone)]
pub enum InitStorageError {
    /// Genesis header found on static files but the database is empty.
    #[error(
        "static files found, but the database is uninitialized. If attempting to re-syncing, delete both."
    )]
    UninitializedDatabase,
    /// An existing genesis block was found in the database, and its hash did not match the hash of
    /// the chainspec.
    #[error(
        "genesis hash in the storage does not match the specified chainspec: chainspec is {chainspec_hash}, database is {storage_hash}"
    )]
    GenesisHashMismatch {
        /// Expected genesis hash.
        chainspec_hash: B256,
        /// Actual genesis hash.
        storage_hash: B256,
    },
    /// Provider error.
    #[error(transparent)]
    Provider(#[from] ProviderError),
    /// State root error while computing the state root
    #[error(transparent)]
    StateRootError(#[from] StateRootError),
    /// State root doesn't match the expected one.
    #[error("state root mismatch: {_0}")]
    StateRootMismatch(GotExpected<B256>),
}

impl From<DatabaseError> for InitStorageError {
    fn from(error: DatabaseError) -> Self {
        Self::Provider(ProviderError::Database(error))
    }
}

/// Write the genesis block if it has not already been written
pub fn init_genesis<PF>(factory: &PF) -> Result<B256, InitStorageError>
where
    PF: DatabaseProviderFactory
        + StaticFileProviderFactory<Primitives: NodePrimitives<BlockHeader: Compact>>
        + ChainSpecProvider
        + StageCheckpointReader
        + BlockNumReader
        + MetadataProvider
        + StorageSettingsCache,
    PF::ProviderRW: StaticFileProviderFactory<Primitives = PF::Primitives>
        + StageCheckpointWriter
        + HistoryWriter
        + HeaderProvider
        + HashingWriter
        + StateWriter
        + TrieWriter
        + MetadataWriter
        + ChainSpecProvider
        + StorageSettingsCache
        + RocksDBProviderFactory
        + AsRef<PF::ProviderRW>,
    PF::ChainSpec: EthChainSpec<Header = <PF::Primitives as NodePrimitives>::BlockHeader>,
{
    init_genesis_with_settings(factory, StorageSettings::base())
}

/// Write the genesis block if it has not already been written with [`StorageSettings`].
pub fn init_genesis_with_settings<PF>(
    factory: &PF,
    genesis_storage_settings: StorageSettings,
) -> Result<B256, InitStorageError>
where
    PF: DatabaseProviderFactory
        + StaticFileProviderFactory<Primitives: NodePrimitives<BlockHeader: Compact>>
        + ChainSpecProvider
        + StageCheckpointReader
        + BlockNumReader
        + MetadataProvider
        + StorageSettingsCache,
    PF::ProviderRW: StaticFileProviderFactory<Primitives = PF::Primitives>
        + StageCheckpointWriter
        + HistoryWriter
        + HeaderProvider
        + HashingWriter
        + StateWriter
        + TrieWriter
        + MetadataWriter
        + ChainSpecProvider
        + StorageSettingsCache
        + RocksDBProviderFactory
        + AsRef<PF::ProviderRW>,
    PF::ChainSpec: EthChainSpec<Header = <PF::Primitives as NodePrimitives>::BlockHeader>,
{
    init_genesis_with_settings_and_validate(factory, genesis_storage_settings, true)
}

/// Write the genesis block if it has not already been written with [`StorageSettings`],
/// optionally validating the DB-resident genesis hash against the chainspec hash.
///
/// Retries interrupted genesis initialization when the Headers checkpoint is absent and the
/// static files contain only the matching genesis block.
pub fn init_genesis_with_settings_and_validate<PF>(
    factory: &PF,
    genesis_storage_settings: StorageSettings,
    validate_genesis_hash: bool,
) -> Result<B256, InitStorageError>
where
    PF: DatabaseProviderFactory
        + StaticFileProviderFactory<Primitives: NodePrimitives<BlockHeader: Compact>>
        + ChainSpecProvider
        + StageCheckpointReader
        + BlockNumReader
        + MetadataProvider
        + StorageSettingsCache,
    PF::ProviderRW: StaticFileProviderFactory<Primitives = PF::Primitives>
        + StageCheckpointWriter
        + HistoryWriter
        + HeaderProvider
        + HashingWriter
        + StateWriter
        + TrieWriter
        + MetadataWriter
        + ChainSpecProvider
        + StorageSettingsCache
        + RocksDBProviderFactory
        + AsRef<PF::ProviderRW>,
    PF::ChainSpec: EthChainSpec<Header = <PF::Primitives as NodePrimitives>::BlockHeader>,
{
    let chain = factory.chain_spec();

    let genesis = chain.genesis();
    let hash = chain.genesis_hash();

    // Get the genesis block number from the chain spec
    let genesis_block_number = chain.genesis_header().number();

    // Check if we already have the genesis header or if we have the wrong one.
    match factory.block_hash(genesis_block_number) {
        Ok(None) | Err(ProviderError::MissingStaticFileBlock(StaticFileSegment::Headers, _)) => {}
        Ok(Some(block_hash)) => {
            if block_hash == hash {
                if factory.get_stage_checkpoint(StageId::Headers)?.is_some() {
                    let stored = factory.storage_settings()?.unwrap_or_else(StorageSettings::v1);
                    if stored != genesis_storage_settings {
                        warn!(
                            target: "reth::storage",
                            ?stored,
                            requested = ?genesis_storage_settings,
                            "Storage settings mismatch detected. Using the stored settings from the existing database."
                        );
                    }

                    debug!("Genesis already written, skipping.");
                    return Ok(hash)
                }

                // A static-first genesis commit can be interrupted before its MDBX transaction
                // commits. The genesis MDBX writes are atomic, so an absent Headers checkpoint
                // permits replay when static files contain only genesis. Reject static files
                // from an already-synced node whose MDBX database was deleted.
                let static_files = factory.static_file_provider();
                let has_non_genesis_static_files = StaticFileSegment::iter().any(|segment| {
                    static_files
                        .get_highest_static_file_block(segment)
                        .is_some_and(|block| block != genesis_block_number) ||
                        static_files
                            .get_lowest_range_start(segment)
                            .is_some_and(|block| block != genesis_block_number) ||
                        (segment.is_tx_based() &&
                            static_files.get_highest_static_file_tx(segment).is_some())
                });
                if has_non_genesis_static_files {
                    error!(target: "reth::storage", "Genesis header found on static files, but database is uninitialized.");
                    return Err(InitStorageError::UninitializedDatabase)
                }

                // Genesis changesets may already have been published. Remove them before replay
                // so storage v2 does not append the same genesis block twice after a restart.
                for segment in
                    [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets]
                {
                    static_files.delete_segment(segment)?;
                }
                warn!(target: "reth::storage", "Resuming interrupted genesis initialization.");
            } else if !validate_genesis_hash {
                warn!(
                    target: "reth::storage",
                    chainspec_hash = %hash,
                    storage_hash = %block_hash,
                    "Genesis hash mismatch with chainspec; trusting DB per --debug.skip-genesis-validation"
                );
                return Ok(block_hash)
            } else {
                return Err(InitStorageError::GenesisHashMismatch {
                    chainspec_hash: hash,
                    storage_hash: block_hash,
                })
            }
        }
        Err(e) => {
            debug!(?e);
            return Err(e.into());
        }
    }

    debug!("Writing genesis block.");

    // Make sure to set storage settings before anything writes
    factory.set_storage_settings_cache(genesis_storage_settings);

    let alloc = &genesis.alloc;

    // use transaction to insert genesis header
    let provider_rw = factory.database_provider_rw()?;

    // Behaviour reserved only for new nodes should be set in the storage settings.
    provider_rw.write_storage_settings(genesis_storage_settings)?;

    // For non-zero genesis blocks, set expected_block_start BEFORE insert_genesis_state.
    // When block_range is None, next_block_number() uses expected_block_start. By default,
    // expected_block_start comes from find_fixed_range which returns the file range start (0),
    // not the genesis block number. This would cause increment_block(N) to fail.
    let static_file_provider = provider_rw.static_file_provider();
    if genesis_block_number > 0 {
        if genesis_storage_settings.storage_v2 {
            static_file_provider
                .get_writer(genesis_block_number, StaticFileSegment::AccountChangeSets)?
                .user_header_mut()
                .set_expected_block_start(genesis_block_number);
        }
        if genesis_storage_settings.storage_v2 {
            static_file_provider
                .get_writer(genesis_block_number, StaticFileSegment::StorageChangeSets)?
                .user_header_mut()
                .set_expected_block_start(genesis_block_number);
        }
    }

    insert_genesis_hashes(&provider_rw, alloc.iter())?;
    insert_genesis_history(&provider_rw, alloc.iter())?;

    // Insert header
    insert_genesis_header(&provider_rw, &chain)?;

    insert_genesis_state(&provider_rw, alloc.iter())?;

    // compute state root to populate trie tables
    compute_state_root(&provider_rw, None)?;

    // set stage checkpoint to genesis block number for all stages
    let checkpoint = StageCheckpoint::new(genesis_block_number);
    for stage in StageId::ALL {
        provider_rw.save_stage_checkpoint(stage, checkpoint)?;
    }

    // Static file segments start empty, so we need to initialize the block range.
    // For genesis blocks with non-zero block numbers, we use get_writer() instead of
    // latest_writer() and set_block_range() to ensure static files start at the correct block.
    let static_file_provider = provider_rw.static_file_provider();

    static_file_provider
        .get_writer(genesis_block_number, StaticFileSegment::Receipts)?
        .user_header_mut()
        .set_block_range(genesis_block_number, genesis_block_number);
    static_file_provider
        .get_writer(genesis_block_number, StaticFileSegment::Transactions)?
        .user_header_mut()
        .set_block_range(genesis_block_number, genesis_block_number);

    if genesis_storage_settings.storage_v2 {
        static_file_provider
            .get_writer(genesis_block_number, StaticFileSegment::TransactionSenders)?
            .user_header_mut()
            .set_block_range(genesis_block_number, genesis_block_number);
    }

    provider_rw.commit()?;

    Ok(hash)
}

/// Inserts the genesis state into the database.
pub fn insert_genesis_state<'a, 'b, Provider>(
    provider: &Provider,
    alloc: impl Iterator<Item = (&'a Address, &'b GenesisAccount)>,
) -> ProviderResult<()>
where
    Provider: StaticFileProviderFactory
        + DBProvider<Tx: DbTxMut>
        + HeaderProvider
        + StateWriter
        + ChainSpecProvider
        + AsRef<Provider>,
{
    let genesis_block_number = provider.chain_spec().genesis_header().number();
    insert_state(provider, alloc, genesis_block_number)
}

/// Inserts state at given block into database.
pub fn insert_state<'a, 'b, Provider>(
    provider: &Provider,
    alloc: impl Iterator<Item = (&'a Address, &'b GenesisAccount)>,
    block: u64,
) -> ProviderResult<()>
where
    Provider: StaticFileProviderFactory
        + DBProvider<Tx: DbTxMut>
        + HeaderProvider
        + StateWriter
        + AsRef<Provider>,
{
    let capacity = alloc.size_hint().1.unwrap_or(0);
    let mut state_init: BundleStateInit =
        AddressMap::with_capacity_and_hasher(capacity, Default::default());
    let mut reverts_init: AddressMap<_> =
        AddressMap::with_capacity_and_hasher(capacity, Default::default());
    let mut contracts: B256Map<Bytecode> =
        B256Map::with_capacity_and_hasher(capacity, Default::default());

    for (address, account) in alloc {
        let bytecode_hash = if let Some(code) = &account.code {
            let bytecode = genesis_bytecode(code);
            let hash = bytecode.hash_slow();
            contracts.insert(hash, bytecode);
            Some(hash)
        } else {
            None
        };

        // get state
        let storage = account
            .storage
            .as_ref()
            .map(|m| {
                m.iter()
                    .map(|(key, value)| {
                        let value = U256::from_be_bytes(value.0);
                        (*key, (U256::ZERO, value))
                    })
                    .collect::<B256Map<_>>()
            })
            .unwrap_or_default();

        reverts_init.insert(
            *address,
            (Some(None), storage.keys().map(|k| StorageEntry::new(*k, U256::ZERO)).collect()),
        );

        state_init.insert(
            *address,
            (None, Some(Account { bytecode_hash, ..Account::from(account) }), storage),
        );
    }
    let all_reverts_init: RevertsInit = HashMap::from_iter([(block, reverts_init)]);

    let execution_outcome = ExecutionOutcome::new_init(
        state_init,
        all_reverts_init,
        contracts,
        Vec::default(),
        block,
        Vec::new(),
    );

    provider.write_state(
        &execution_outcome,
        OriginalValuesKnown::Yes,
        StateWriteConfig::default(),
    )?;

    trace!(target: "reth::cli", "Inserted state");

    Ok(())
}

/// Inserts hashes for the genesis state.
pub fn insert_genesis_hashes<'a, 'b, Provider>(
    provider: &Provider,
    alloc: impl Iterator<Item = (&'a Address, &'b GenesisAccount)> + Clone,
) -> ProviderResult<()>
where
    Provider: DBProvider<Tx: DbTxMut> + HashingWriter,
{
    // insert and hash accounts to hashing table
    let alloc_accounts = alloc.clone().map(|(addr, account)| (*addr, Some(Account::from(account))));
    provider.insert_account_for_hashing(alloc_accounts)?;

    trace!(target: "reth::cli", "Inserted account hashes");

    let alloc_storage = alloc.filter_map(|(addr, account)| {
        // only return Some if there is storage
        account.storage.as_ref().map(|storage| {
            (*addr, storage.iter().map(|(&key, &value)| StorageEntry { key, value: value.into() }))
        })
    });
    provider.insert_storage_for_hashing(alloc_storage)?;

    trace!(target: "reth::cli", "Inserted storage hashes");

    Ok(())
}

/// Inserts header for the genesis state.
pub fn insert_genesis_header<Provider, Spec>(
    provider: &Provider,
    chain: &Spec,
) -> ProviderResult<()>
where
    Provider: StaticFileProviderFactory<Primitives: NodePrimitives<BlockHeader: Compact>>
        + DBProvider<Tx: DbTxMut>,
    Spec: EthChainSpec<Header = <Provider::Primitives as NodePrimitives>::BlockHeader>,
{
    let (header, block_hash) = (chain.genesis_header(), chain.genesis_hash());
    let static_file_provider = provider.static_file_provider();

    // Get the actual genesis block number from the header
    let genesis_block_number = header.number();

    match static_file_provider.block_hash(genesis_block_number) {
        Ok(None) | Err(ProviderError::MissingStaticFileBlock(StaticFileSegment::Headers, _)) => {
            let difficulty = header.difficulty();

            // For genesis blocks with non-zero block numbers, we need to ensure they are stored
            // in the correct static file range. We use get_writer() with the genesis block number
            // to ensure the genesis block is stored in the correct static file range.
            let mut writer = static_file_provider
                .get_writer(genesis_block_number, StaticFileSegment::Headers)?;

            // For non-zero genesis blocks, we need to set block range to genesis_block_number and
            // append header without increment block
            if genesis_block_number > 0 {
                writer
                    .user_header_mut()
                    .set_block_range(genesis_block_number, genesis_block_number);
                writer.append_header_direct(header, difficulty, &block_hash)?;
            } else {
                // For zero genesis blocks, use normal append_header
                writer.append_header(header, &block_hash)?;
            }
        }
        Ok(Some(_)) => {}
        Err(e) => return Err(e),
    }

    provider.tx_ref().put::<tables::HeaderNumbers>(block_hash, genesis_block_number)?;
    provider.tx_ref().put::<tables::BlockBodyIndices>(genesis_block_number, Default::default())?;

    Ok(())
}

/// Reads account state from a [`BufRead`] reader and initializes it at the highest block that can
/// be found on database.
///
/// It's similar to [`init_genesis`] but supports importing state too big to fit in memory, and can
/// be set to the highest block present. One practical usecase is to import OP mainnet state at
/// bedrock transition block.
pub fn init_from_state_dump<PF>(
    mut reader: impl BufRead,
    provider_factory: &PF,
    etl_config: EtlConfig,
) -> eyre::Result<B256>
where
    PF: DatabaseProviderFactory<
        ProviderRW: StaticFileProviderFactory
                        + DBProvider<Tx: DbTxMut>
                        + BlockNumReader
                        + ChainSpecProvider
                        + StageCheckpointWriter
                        + HistoryWriter
                        + HeaderProvider
                        + HashingWriter
                        + TrieWriter
                        + StateWriter
                        + StorageSettingsCache
                        + RocksDBProviderFactory
                        + AsRef<PF::ProviderRW>,
    >,
{
    if etl_config.file_size == 0 {
        return Err(eyre::eyre!("ETL file size cannot be zero"))
    }

    let (block, hash, expected_state_root) = {
        let provider_rw = provider_factory.database_provider_rw()?;
        let block = provider_rw.last_block_number()?;
        let hash = provider_rw
            .block_hash(block)?
            .ok_or_else(|| eyre::eyre!("Block hash not found for block {}", block))?;
        let header = provider_rw
            .header_by_number(block)?
            .map(|h| SealedHeader::new(h, hash))
            .ok_or_else(|| ProviderError::HeaderNotFound(block.into()))?;
        let state_root = header.state_root();

        debug!(target: "reth::cli",
            block,
            chain=%provider_rw.chain_spec().chain(),
            "Initializing state at block"
        );

        (block, hash, state_root)
    };

    // first line can be state root
    let dump_state_root = parse_state_root(&mut reader)?;
    if expected_state_root != dump_state_root {
        error!(target: "reth::cli",
            ?dump_state_root,
            ?expected_state_root,
            "State root from state dump does not match state root in current header."
        );
        return Err(InitStorageError::StateRootMismatch(GotExpected {
            got: dump_state_root,
            expected: expected_state_root,
        })
        .into())
    }

    // remaining lines are accounts
    let collector = parse_accounts(&mut reader, etl_config)?;

    // write state to db with chunked commits to avoid OOM
    dump_state(collector, provider_factory, block)?;

    info!(target: "reth::cli", "All accounts written to database, starting state root computation (may take some time)");

    // clear trie tables so state root is computed from scratch
    {
        let provider_rw = provider_factory.database_provider_rw()?;
        provider_rw.tx_ref().clear::<tables::AccountsTrie>()?;
        provider_rw.tx_ref().clear::<tables::StoragesTrie>()?;
        provider_rw.commit()?;
    }

    // compute and compare state root
    let computed_state_root = compute_state_root_chunked(provider_factory)?;
    if computed_state_root == expected_state_root {
        info!(target: "reth::cli",
            ?computed_state_root,
            "Computed state root matches state root in state dump"
        );
    } else {
        error!(target: "reth::cli",
            ?computed_state_root,
            ?expected_state_root,
            "Computed state root does not match state root in state dump"
        );

        return Err(InitStorageError::StateRootMismatch(GotExpected {
            got: computed_state_root,
            expected: expected_state_root,
        })
        .into())
    }

    // insert sync stages for stages that require state
    {
        let provider_rw = provider_factory.database_provider_rw()?;
        for stage in StageId::STATE_REQUIRED {
            provider_rw.save_stage_checkpoint(stage, StageCheckpoint::new(block))?;
        }
        provider_rw.commit()?;
    }

    Ok(hash)
}

/// Parses and returns expected state root.
fn parse_state_root(reader: &mut impl BufRead) -> eyre::Result<B256> {
    let mut line = String::new();
    reader.read_line(&mut line)?;

    let expected_state_root = serde_json::from_str::<StateRoot>(&line)?.root;
    trace!(target: "reth::cli",
        root=%expected_state_root,
        "Read state root from file"
    );
    Ok(expected_state_root)
}

/// Parses accounts and pushes them to a [`Collector`].
fn parse_accounts(
    reader: impl BufRead,
    etl_config: EtlConfig,
) -> Result<Collector<Address, GenesisAccount>, eyre::Error> {
    let mut collector = Collector::new(etl_config.file_size, etl_config.dir);
    let mut parsed_accounts = 0usize;

    let stream =
        serde_json::Deserializer::from_reader(reader).into_iter::<GenesisAccountWithAddress>();
    for account in stream {
        let GenesisAccountWithAddress { genesis_account, address } = account?;
        collector.insert(address, genesis_account)?;

        parsed_accounts += 1;
        if parsed_accounts.is_multiple_of(100_000) {
            info!(target: "reth::cli", parsed_accounts, "Parsed accounts");
        }
    }

    Ok(collector)
}

/// Takes a [`Collector`] and writes all accounts directly to database tables.
///
/// This bypasses the higher-level `insert_state`/`insert_genesis_hashes`/`insert_history`
/// functions which build intermediate structures (`BundleStateInit`, `RevertsInit`,
/// `ExecutionOutcome`) that duplicate all storage data 2-3x in memory. For accounts with
/// millions of storage entries this causes OOM.
///
/// Instead, each account is written directly to all required tables using cursor operations,
/// using `append`/`append_dup` for sorted tables where possible (MDBX fast path that skips
/// B-tree traversal). Commits happen every [`STORAGE_COMMIT_THRESHOLD`] storage units to
/// bound MDBX dirty page accumulation.
///
/// The dump is written over the state already in the database (e.g. the genesis alloc written by
/// `init-state --without-evm`): each dump slot replaces the same existing slot, while existing
/// accounts and slots the dump omits are left untouched. Replaced accounts and slots keep their
/// history: the change sets record their previous values and `block` is appended to their existing
/// history shards.
///
/// NOTE: This function is not idempotent. If the process crashes mid-import, the database
/// must be wiped before retrying.
fn dump_state<PF>(
    mut collector: Collector<Address, GenesisAccount>,
    provider_factory: &PF,
    block: u64,
) -> Result<(), eyre::Error>
where
    PF: DatabaseProviderFactory<ProviderRW: DBProvider<Tx: DbTxMut>>,
    PF::ProviderRW: StaticFileProviderFactory + StorageSettingsCache + RocksDBProviderFactory,
{
    let storage_settings = provider_factory.database_provider_rw()?.cached_storage_settings();
    if storage_settings.storage_v2 {
        return dump_state_v2(collector, provider_factory, block)
    }

    let accounts_len = collector.len();
    let mut total_accounts: usize = 0;
    let mut storage_units: usize = 0;

    // pre-allocate the history list once — every entry uses the same single-block bitmap
    let history_list = IntegerList::new([block])?;

    // track seen bytecode hashes to avoid re-hashing and re-writing duplicates
    let mut seen_bytecodes: B256Set = B256Set::default();

    let mut provider_rw = provider_factory.database_provider_rw()?;

    for entry in collector.iter()? {
        let (address_raw, account_raw) = entry?;
        let (address, _) = Address::from_compact(address_raw.as_slice(), address_raw.len());
        let (account, _) = GenesisAccount::from_compact(account_raw.as_slice(), account_raw.len());
        // Free the encoded account before its storage is sorted and written.
        drop(account_raw);

        let account_storage_len = account.storage.as_ref().map_or(0, |s| s.len());
        let account_units = 1 + account_storage_len;

        // commit before this account would push us over the threshold
        if storage_units > 0 && storage_units + account_units > STORAGE_COMMIT_THRESHOLD {
            provider_rw.commit()?;
            provider_rw = provider_factory.database_provider_rw()?;
            info!(target: "reth::cli",
                total_accounts,
                accounts_len,
                storage_units,
                "Committed chunk"
            );
            storage_units = 0;
            seen_bytecodes = B256Set::default();
        }

        write_account_to_db(
            provider_rw.tx_ref(),
            &address,
            &account,
            block,
            &history_list,
            &mut seen_bytecodes,
        )?;

        total_accounts += 1;
        storage_units += account_units;

        if total_accounts.is_multiple_of(100_000) {
            info!(target: "reth::cli", total_accounts, accounts_len, "Writing accounts...");
        }
    }

    // commit final batch
    provider_rw.commit()?;

    info!(target: "reth::cli", total_accounts, "All accounts written to database");

    Ok(())
}

fn dump_state_v2<PF>(
    mut collector: Collector<Address, GenesisAccount>,
    provider_factory: &PF,
    block: u64,
) -> Result<(), eyre::Error>
where
    PF: DatabaseProviderFactory<
        ProviderRW: StaticFileProviderFactory
                        + DBProvider<Tx: DbTxMut>
                        + StorageSettingsCache
                        + RocksDBProviderFactory,
    >,
{
    let accounts_len = collector.len();
    let mut total_accounts: usize = 0;
    let mut storage_units: usize = 0;

    // pre-allocate the history list once — every entry uses the same single-block bitmap
    let history_list = IntegerList::new([block])?;

    // track seen bytecode hashes to avoid re-hashing and re-writing duplicates
    let mut seen_bytecodes: B256Set = B256Set::default();

    let mut provider_rw = provider_factory.database_provider_rw()?;
    let static_file_provider = provider_rw.static_file_provider();
    let rocksdb_provider = provider_rw.rocksdb_provider();
    let mut history_batch = rocksdb_provider.batch_with_auto_commit();
    if snapshot_state_tables_empty(provider_rw.tx_ref())? {
        reset_pre_snapshot_changesets(&static_file_provider, block)?;
    }

    {
        let mut account_changeset_writer =
            static_file_provider.get_writer(block, StaticFileSegment::AccountChangeSets)?;
        let mut storage_changeset_writer =
            static_file_provider.get_writer(block, StaticFileSegment::StorageChangeSets)?;
        // A genesis file recreated by the reset above starts at genesis, as `init_genesis` makes
        // it, instead of being padded with empty blocks from the start of its fixed range.
        let genesis_block = static_file_provider.genesis_block_number();
        for writer in [&mut account_changeset_writer, &mut storage_changeset_writer] {
            if writer.user_header().block_range().is_none() &&
                writer.user_header().expected_block_range().contains(genesis_block)
            {
                writer.user_header_mut().set_expected_block_start(genesis_block);
            }
        }
        prepare_account_changeset_writer(&mut account_changeset_writer, block)?;
        prepare_storage_changeset_writer(&mut storage_changeset_writer, block)?;

        for entry in collector.iter()? {
            let (address_raw, account_raw) = entry?;
            let (address, _) = Address::from_compact(address_raw.as_slice(), address_raw.len());
            let (account, _) =
                GenesisAccount::from_compact(account_raw.as_slice(), account_raw.len());
            // Free the encoded account before its storage is sorted and written.
            drop(account_raw);

            let account_storage_len = account.storage.as_ref().map_or(0, |s| s.len());
            let account_units = 1 + account_storage_len;

            // commit before this account would push us over the threshold
            if storage_units > 0 && storage_units + account_units > STORAGE_COMMIT_THRESHOLD {
                history_batch.commit()?;
                commit_mdbx_only(provider_rw)?;
                provider_rw = provider_factory.database_provider_rw()?;
                history_batch = rocksdb_provider.batch_with_auto_commit();
                info!(target: "reth::cli",
                    total_accounts,
                    accounts_len,
                    storage_units,
                    "Committed chunk"
                );
                storage_units = 0;
                seen_bytecodes = B256Set::default();
            }

            write_account_to_db_v2(
                provider_rw.tx_ref(),
                (&mut account_changeset_writer, &mut storage_changeset_writer),
                &mut history_batch,
                &address,
                &account,
                block,
                &history_list,
                &mut seen_bytecodes,
            )?;

            total_accounts += 1;
            storage_units += account_units;

            if total_accounts.is_multiple_of(100_000) {
                info!(target: "reth::cli", total_accounts, accounts_len, "Writing accounts...");
            }
        }
    }

    history_batch.commit()?;
    commit_mdbx_only(provider_rw)?;
    static_file_provider.finalize()?;

    info!(target: "reth::cli", total_accounts, "All accounts written to database");

    Ok(())
}

fn prepare_account_changeset_writer<N: NodePrimitives>(
    writer: &mut reth_provider::providers::StaticFileProviderRWRefMut<'_, N>,
    block: u64,
) -> ProviderResult<()> {
    let next_block = writer.next_block_number();
    if next_block < block {
        info!(
            target: "reth::cli",
            from_block = next_block,
            to_block = block - 1,
            "Padding empty account changesets before state import"
        );
        for empty_block in next_block..block {
            writer.append_account_changeset(Vec::new(), empty_block)?;
            if empty_block > next_block && empty_block.is_multiple_of(1_000_000) {
                info!(
                    target: "reth::cli",
                    padded_to_block = empty_block,
                    "Padded empty account changesets"
                );
            }
        }
    }

    writer.begin_account_changeset(block)
}

fn prepare_storage_changeset_writer<N: NodePrimitives>(
    writer: &mut reth_provider::providers::StaticFileProviderRWRefMut<'_, N>,
    block: u64,
) -> ProviderResult<()> {
    let next_block = writer.next_block_number();
    if next_block < block {
        info!(
            target: "reth::cli",
            from_block = next_block,
            to_block = block - 1,
            "Padding empty storage changesets before state import"
        );
        for empty_block in next_block..block {
            writer.append_storage_changeset(Vec::new(), empty_block)?;
            if empty_block > next_block && empty_block.is_multiple_of(1_000_000) {
                info!(
                    target: "reth::cli",
                    padded_to_block = empty_block,
                    "Padded empty storage changesets"
                );
            }
        }
    }

    writer.begin_storage_changeset(block)
}

fn snapshot_state_tables_empty<TX: reth_db_api::transaction::DbTx>(
    tx: &TX,
) -> ProviderResult<bool> {
    Ok(tx.entries::<tables::PlainAccountState>()? == 0 &&
        tx.entries::<tables::PlainStorageState>()? == 0 &&
        tx.entries::<tables::HashedAccounts>()? == 0 &&
        tx.entries::<tables::HashedStorages>()? == 0 &&
        tx.entries::<tables::AccountChangeSets>()? == 0 &&
        tx.entries::<tables::StorageChangeSets>()? == 0 &&
        tx.entries::<tables::Bytecodes>()? == 0)
}

/// Resets changeset segments that end before the import block or consist of an empty genesis file.
/// The caller has checked that the current state tables are empty. Validate both segments before
/// removing either, since v2 history can exist even when those tables are empty.
fn reset_pre_snapshot_changesets<N: NodePrimitives>(
    static_file_provider: &reth_provider::providers::StaticFileProvider<N>,
    block: u64,
) -> ProviderResult<()> {
    if block == 0 {
        return Ok(())
    }

    let mut segments_to_reset = Vec::new();
    for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets] {
        let Some(highest_block) = static_file_provider.get_highest_static_file_block(segment)
        else {
            continue;
        };
        if highest_block >= block {
            let is_empty_genesis_file = highest_block == block &&
                block == static_file_provider.genesis_block_number() &&
                static_file_provider.get_lowest_range_end(segment) == Some(block) &&
                static_file_provider
                    .get_segment_provider_for_block(segment, block, None)?
                    .rows() ==
                    0;
            if !is_empty_genesis_file {
                return Err(ProviderError::UnexpectedStaticFileBlockNumber(
                    segment,
                    block,
                    highest_block.saturating_add(1),
                ));
            }
        }
        segments_to_reset.push((segment, highest_block));
    }

    for (segment, highest_block) in segments_to_reset {
        info!(
            target: "reth::cli",
            ?segment,
            highest_block,
            import_block = block,
            "Resetting pre-snapshot changeset static files before state import"
        );
        static_file_provider.delete_segment(segment)?;
    }

    Ok(())
}

fn commit_mdbx_only<Provider>(provider: Provider) -> ProviderResult<()>
where
    Provider: DBProvider<Tx: DbTxMut>,
{
    reth_db_api::transaction::DbTx::commit(provider.into_tx()).map_err(ProviderError::from)
}

/// Writes one storage slot into a `DupSort` storage table, replacing any existing entry for the
/// same slot, and returns the replaced value.
///
/// On `DupSort` tables `upsert`/`append_dup` add a new duplicate instead of replacing an entry with
/// the same subkey, so a slot already written from the genesis alloc has to be deleted first. Only
/// that slot is touched: a state dump may omit an account's slots that are unchanged since genesis,
/// so the account's other existing slots must survive. A zero value deletes the slot.
fn replace_storage_slot<T, C>(
    cursor: &mut C,
    key: T::Key,
    entry: StorageEntry,
) -> Result<Option<U256>, DatabaseError>
where
    T: DupSort<SubKey = B256, Value = StorageEntry>,
    T::Key: Clone,
    C: DbDupCursorRO<T> + DbCursorRW<T>,
{
    let previous = cursor
        .seek_by_key_subkey(key.clone(), entry.key)?
        .filter(|existing| existing.key == entry.key)
        .map(|existing| existing.value);
    if previous.is_some() {
        cursor.delete_current()?;
    }
    if !entry.value.is_zero() {
        cursor.upsert(key, &entry)?;
    }
    Ok(previous)
}

/// Appends an account's non-zero storage to `HashedStorages` sorted by hashed slot, so each page
/// is written once instead of being revisited by random-order inserts. The account must have no
/// `HashedStorages` entries yet.
fn append_hashed_storage<C>(
    cursor: &mut C,
    hashed_address: B256,
    storage: &BTreeMap<B256, B256>,
) -> Result<(), DatabaseError>
where
    C: DbDupCursorRW<tables::HashedStorages>,
{
    let mut entries = Vec::with_capacity(storage.len());
    entries.extend(storage.iter().filter(|(_, value)| !value.is_zero()).map(|(key, value)| {
        StorageEntry { key: keccak256(key), value: U256::from_be_bytes(value.0) }
    }));
    entries.sort_unstable_by_key(|entry| entry.key);
    entries.into_iter().try_for_each(|entry| cursor.append_dup(hashed_address, entry))
}

/// Returns the last history shard of an account or slot whose existing state the dump replaces,
/// with `block` appended.
///
/// Existing state comes from the genesis alloc, so the shard holds at most the genesis block and
/// never needs rechunking. `block` is not appended again when the dump is imported at the genesis
/// block itself.
fn history_shard_with_block(
    shard: Option<IntegerList>,
    block: u64,
) -> Result<IntegerList, IntegerListError> {
    let mut shard = shard.unwrap_or_else(IntegerList::empty);
    if shard.max().is_none_or(|last| last < block) {
        shard.push(block)?;
    }
    Ok(shard)
}

/// Writes a single account and all its storage to every required DB table directly,
/// without building intermediary structures.
///
/// Uses `append_dup` for `DupSort` tables where insertion order matches key order (the ETL
/// collector sorts by address, so `AccountChangeSets` and `StorageChangeSets` receive data in
/// sorted order within each account). State tables use `put`/`upsert` to replace existing
/// genesis entries, with storage slots deleted before replacement. Hashed storage of an account
/// without existing storage is appended instead; see [`append_hashed_storage`].
#[allow(clippy::clone_on_copy)]
fn write_account_to_db<TX: DbTx + DbTxMut>(
    tx: &TX,
    address: &Address,
    genesis_account: &GenesisAccount,
    block: u64,
    history_list: &IntegerList,
    seen_bytecodes: &mut B256Set,
) -> Result<(), eyre::Error> {
    let bytecode_hash = if let Some(code) = &genesis_account.code {
        let bytecode = genesis_bytecode(code);
        let hash = bytecode.hash_slow();
        if seen_bytecodes.insert(hash) {
            tx.put::<tables::Bytecodes>(hash, bytecode)?;
        }
        Some(hash)
    } else {
        None
    };

    let account = Account { bytecode_hash, ..Account::from(genesis_account) };

    let hashed_address = keccak256(address);
    let previous_account = tx.get::<tables::PlainAccountState>(*address)?;
    let replaces_account = previous_account.is_some();

    // plain state — sorted by address (ETL order), use append
    tx.put::<tables::PlainAccountState>(*address, account.clone())?;

    // hashed state — unsorted (keccak scrambles order), must use put
    tx.put::<tables::HashedAccounts>(hashed_address, account)?;

    // account changeset — DupSort keyed by block, subkey sorted by address (ETL order)
    let mut acct_cs_cursor = tx.cursor_dup_write::<tables::AccountChangeSets>()?;
    acct_cs_cursor
        .append_dup(block, AccountBeforeTx { address: *address, info: previous_account })?;

    // account history
    let history_key = ShardedKey::new(*address, u64::MAX);
    let account_history = if replaces_account {
        history_shard_with_block(tx.get::<tables::AccountsHistory>(history_key.clone())?, block)?
    } else {
        history_list.clone()
    };
    tx.put::<tables::AccountsHistory>(history_key, account_history)?;

    // storage entries: each dump slot replaces the same slot from the genesis alloc, other existing
    // slots of the account stay (see `replace_storage_slot`).
    if let Some(storage) = &genesis_account.storage {
        let mut hashed_storage_cursor = tx.cursor_dup_write::<tables::HashedStorages>()?;
        let mut plain_storage_cursor = tx.cursor_dup_write::<tables::PlainStorageState>()?;
        let mut storage_cs_cursor = tx.cursor_dup_write::<tables::StorageChangeSets>()?;

        let replaces_hashed_storage = hashed_storage_cursor.seek_exact(hashed_address)?.is_some();
        if !replaces_hashed_storage {
            append_hashed_storage(&mut hashed_storage_cursor, hashed_address, storage)?;
        }

        for (&key, &value) in storage {
            let value_u256 = U256::from_be_bytes(value.0);

            let previous_value = replace_storage_slot(
                &mut plain_storage_cursor,
                *address,
                StorageEntry { key, value: value_u256 },
            )?;
            if replaces_hashed_storage {
                replace_storage_slot(
                    &mut hashed_storage_cursor,
                    hashed_address,
                    StorageEntry { key: keccak256(key), value: value_u256 },
                )?;
            }

            // storage changeset — sorted by (block, address), then by key via append_dup
            storage_cs_cursor.append_dup(
                BlockNumberAddress((block, *address)),
                StorageEntry { key, value: previous_value.unwrap_or_default() },
            )?;

            // storage history
            let history_key = StorageShardedKey::new(*address, key, u64::MAX);
            let storage_history = if previous_value.is_some() {
                history_shard_with_block(
                    tx.get::<tables::StoragesHistory>(history_key.clone())?,
                    block,
                )?
            } else {
                history_list.clone()
            };
            tx.put::<tables::StoragesHistory>(history_key, storage_history)?;
        }
    }

    Ok(())
}

/// Writes a single account to the v2 storage destinations.
///
/// Storage v2 uses hashed state as the canonical state, static-file change sets, and `RocksDB`
/// history indices. The ETL collector yields accounts sorted by address and genesis storage is a
/// `BTreeMap`, so the streaming static-file writes preserve the required order.
#[expect(clippy::too_many_arguments)]
fn write_account_to_db_v2<TX, N>(
    tx: &TX,
    changeset_writers: (
        &mut reth_provider::providers::StaticFileProviderRWRefMut<'_, N>,
        &mut reth_provider::providers::StaticFileProviderRWRefMut<'_, N>,
    ),
    history_batch: &mut reth_provider::providers::RocksDBBatch<'_>,
    address: &Address,
    genesis_account: &GenesisAccount,
    block: u64,
    history_list: &IntegerList,
    seen_bytecodes: &mut B256Set,
) -> Result<(), eyre::Error>
where
    TX: DbTx + DbTxMut,
    N: NodePrimitives,
{
    let bytecode_hash = if let Some(code) = &genesis_account.code {
        let bytecode = genesis_bytecode(code);
        let hash = bytecode.hash_slow();
        if seen_bytecodes.insert(hash) {
            tx.put::<tables::Bytecodes>(hash, bytecode)?;
        }
        Some(hash)
    } else {
        None
    };

    let account = Account { bytecode_hash, ..Account::from(genesis_account) };

    let hashed_address = keccak256(address);
    let (account_changeset_writer, storage_changeset_writer) = changeset_writers;

    let previous_account = tx.get::<tables::HashedAccounts>(hashed_address)?;
    let replaces_account = previous_account.is_some();
    tx.put::<tables::HashedAccounts>(hashed_address, account)?;
    account_changeset_writer.append_account_changeset_entry(AccountBeforeTx {
        address: *address,
        info: previous_account,
    })?;
    let history_key = ShardedKey::new(*address, u64::MAX);
    if replaces_account {
        let account_history = history_shard_with_block(
            history_batch.get::<tables::AccountsHistory>(history_key.clone())?,
            block,
        )?;
        history_batch.put::<tables::AccountsHistory>(history_key, &account_history)?;
    } else {
        history_batch.put::<tables::AccountsHistory>(history_key, history_list)?;
    }

    if let Some(storage) = &genesis_account.storage {
        // Each dump slot replaces the same slot from the genesis alloc; see `replace_storage_slot`.
        // An account without existing storage has its storage appended instead.
        let mut hashed_storage_cursor = tx.cursor_dup_write::<tables::HashedStorages>()?;
        let replaces_storage = hashed_storage_cursor.seek_exact(hashed_address)?.is_some();
        if !replaces_storage {
            append_hashed_storage(&mut hashed_storage_cursor, hashed_address, storage)?;
        }

        for (&key, &value) in storage {
            let previous_value = if replaces_storage {
                replace_storage_slot(
                    &mut hashed_storage_cursor,
                    hashed_address,
                    StorageEntry { key: keccak256(key), value: U256::from_be_bytes(value.0) },
                )?
            } else {
                None
            };

            storage_changeset_writer.append_storage_changeset_entry(
                reth_db_api::models::StorageBeforeTx {
                    address: *address,
                    key,
                    value: previous_value.unwrap_or_default(),
                },
            )?;

            let history_key = StorageShardedKey::new(*address, key, u64::MAX);
            if previous_value.is_some() {
                let storage_history = history_shard_with_block(
                    history_batch.get::<tables::StoragesHistory>(history_key.clone())?,
                    block,
                )?;
                history_batch.put::<tables::StoragesHistory>(history_key, &storage_history)?;
            } else {
                history_batch.put::<tables::StoragesHistory>(history_key, history_list)?;
            }
        }
    }

    Ok(())
}

/// Computes the state root (from scratch) based on the accounts and storages present in the
/// database.
fn compute_state_root<Provider>(
    provider: &Provider,
    prefix_sets: Option<TriePrefixSets>,
) -> Result<B256, InitStorageError>
where
    Provider: DBProvider<Tx: DbTxMut> + TrieWriter + StorageSettingsCache,
{
    reth_trie_db::with_adapter!(provider, |A| {
        compute_state_root_inner::<_, A>(provider, prefix_sets)
    })
}

fn compute_state_root_inner<Provider, A>(
    provider: &Provider,
    prefix_sets: Option<TriePrefixSets>,
) -> Result<B256, InitStorageError>
where
    Provider: DBProvider<Tx: DbTxMut> + TrieWriter + StorageSettingsCache,
    A: reth_trie_db::TrieTableAdapter,
{
    trace!(target: "reth::cli", "Computing state root");

    let tx = provider.tx_ref();
    let mut intermediate_state: Option<IntermediateStateRootState> = None;
    let mut total_flushed_updates = 0;

    loop {
        let mut state_root =
            DbStateRoot::<_, A>::from_tx(tx).with_intermediate_state(intermediate_state);

        if let Some(sets) = prefix_sets.clone() {
            state_root = state_root.with_prefix_sets(sets);
        }

        match state_root.root_with_progress()? {
            StateRootProgress::Progress(state, _, updates) => {
                let updated_len = provider.write_trie_updates(updates)?;
                total_flushed_updates += updated_len;

                trace!(target: "reth::cli",
                    last_account_key = %state.account_root_state.last_hashed_key,
                    updated_len,
                    total_flushed_updates,
                    "Flushing trie updates"
                );

                intermediate_state = Some(*state);

                if total_flushed_updates.is_multiple_of(SOFT_LIMIT_COUNT_FLUSHED_UPDATES) {
                    info!(target: "reth::cli",
                        total_flushed_updates,
                        "Flushing trie updates"
                    );
                }
            }
            StateRootProgress::Complete(root, _, updates) => {
                let updated_len = provider.write_trie_updates(updates)?;
                total_flushed_updates += updated_len;

                trace!(target: "reth::cli",
                    %root,
                    updated_len,
                    total_flushed_updates,
                    "State root has been computed"
                );

                return Ok(root)
            }
        }
    }
}

/// Computes the state root (from scratch) with periodic commits to free MDBX dirty pages.
///
/// Opens a fresh transaction each iteration to release dirty pages, preventing OOM on large
/// states where trie updates accumulate gigabytes of MDBX dirty pages.
fn compute_state_root_chunked<PF>(provider_factory: &PF) -> Result<B256, InitStorageError>
where
    PF: DatabaseProviderFactory<
        ProviderRW: DBProvider<Tx: DbTxMut> + TrieWriter + StorageSettingsCache,
    >,
{
    let provider_rw = provider_factory.database_provider_rw().map_err(provider_db_err)?;

    reth_trie_db::with_adapter!(&provider_rw, |A| {
        drop(provider_rw);
        compute_state_root_chunked_inner::<PF, A>(provider_factory)
    })
}

fn compute_state_root_chunked_inner<PF, A>(provider_factory: &PF) -> Result<B256, InitStorageError>
where
    PF: DatabaseProviderFactory<
        ProviderRW: DBProvider<Tx: DbTxMut> + TrieWriter + StorageSettingsCache,
    >,
    A: reth_trie_db::TrieTableAdapter,
{
    trace!(target: "reth::cli", "Computing state root");

    let mut intermediate_state: Option<IntermediateStateRootState> = None;
    let mut total_flushed_updates = 0;

    loop {
        let provider_rw = provider_factory.database_provider_rw().map_err(provider_db_err)?;
        let tx = provider_rw.tx_ref();

        let state_root = DbStateRoot::<_, A>::from_tx(tx)
            .with_intermediate_state(intermediate_state.take())
            .with_threshold(STATE_ROOT_COMMIT_THRESHOLD);

        match state_root.root_with_progress()? {
            StateRootProgress::Progress(state, _, updates) => {
                let updated_len = provider_rw.write_trie_updates(updates)?;
                total_flushed_updates += updated_len;

                info!(target: "reth::cli",
                    last_account_key = %state.account_root_state.last_hashed_key,
                    updated_len,
                    total_flushed_updates,
                    "Flushing trie updates (committing to free memory)"
                );

                intermediate_state = Some(*state);
                provider_rw.commit().map_err(provider_db_err)?;
            }
            StateRootProgress::Complete(root, _, updates) => {
                let updated_len = provider_rw.write_trie_updates(updates)?;
                total_flushed_updates += updated_len;

                info!(target: "reth::cli",
                    %root,
                    updated_len,
                    total_flushed_updates,
                    "State root computation complete"
                );

                provider_rw.commit().map_err(provider_db_err)?;
                return Ok(root)
            }
        }
    }
}

/// Converts a provider error into an [`InitStorageError`].
fn provider_db_err(e: impl std::fmt::Display) -> InitStorageError {
    InitStorageError::from(StateRootError::Database(DatabaseError::Other(e.to_string())))
}

/// Creates [`Bytecode`] from genesis or state-dump account code.
///
/// Code is stored as given, like geth does. Code that starts with the EIP-7702 magic but is not a
/// valid delegation designator becomes legacy code instead of an error.
fn genesis_bytecode(code: &Bytes) -> Bytecode {
    Bytecode(evm2::bytecode::Bytecode::from_stored(code.clone()))
}

/// Type to deserialize state root from state dump file.
#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct StateRoot {
    root: B256,
}

/// An account as in the state dump file. This contains a [`GenesisAccount`] and the account's
/// address.
#[derive(Debug, Serialize, Deserialize)]
struct GenesisAccountWithAddress {
    /// The account's balance, nonce, code, and storage.
    #[serde(flatten)]
    genesis_account: GenesisAccount,
    /// The account's address.
    address: Address,
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::constants::{
        HOLESKY_GENESIS_HASH, MAINNET_GENESIS_HASH, SEPOLIA_GENESIS_HASH,
    };
    use alloy_genesis::Genesis;
    use evm2::constants::{EIP7702_MAGIC_BYTES, EIP7702_VERSION};
    use reth_chainspec::{Chain, ChainSpec, HOLESKY, MAINNET, SEPOLIA};
    use reth_db::DatabaseEnv;
    use reth_db_api::{
        cursor::DbCursorRO,
        models::{
            storage_sharded_key::StorageShardedKey, AccountBeforeTx, IntegerList, ShardedKey,
            StorageBeforeTx,
        },
        table::{Table, TableRow},
        transaction::DbTx,
        Database,
    };
    use reth_provider::{
        test_utils::{create_test_provider_factory_with_chain_spec, MockNodeTypesWithDB},
        ProviderFactory, RocksDBProviderFactory,
    };
    use reth_storage_overlay::OverlayManager;
    use std::{collections::BTreeMap, sync::Arc};

    fn collect_table_entries<DB, T>(
        tx: &<DB as Database>::TX,
    ) -> Result<Vec<TableRow<T>>, InitStorageError>
    where
        DB: Database,
        T: Table,
    {
        Ok(tx.cursor_read::<T>()?.walk_range(..)?.collect::<Result<Vec<_>, _>>()?)
    }

    #[test]
    fn parse_accounts_streams_jsonl_accounts() {
        let input = br#"{"address":"0x0000000000000000000000000000000000000002","balance":"0x2"}
{"address":"0x0000000000000000000000000000000000000001","balance":"0x1"}
"#;

        let mut collector =
            parse_accounts(&input[..], EtlConfig::new(None, 128)).expect("parse succeeds");

        let accounts = collector
            .iter()
            .unwrap()
            .map(|entry| {
                let (address_raw, account_raw) = entry.unwrap();
                let (address, _) = Address::from_compact(address_raw.as_slice(), address_raw.len());
                let (account, _) =
                    GenesisAccount::from_compact(account_raw.as_slice(), account_raw.len());
                (address, account.balance)
            })
            .collect::<Vec<_>>();

        assert_eq!(
            accounts,
            vec![
                (Address::with_last_byte(1), U256::ONE),
                (Address::with_last_byte(2), U256::from(2))
            ]
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn dump_state_uses_storage_v2_destinations() {
        let storage_key = B256::with_last_byte(3);
        let input = br#"{"address":"0x0000000000000000000000000000000000000001","balance":"0x1"}
{"address":"0x0000000000000000000000000000000000000002","balance":"0x0","storage":{"0x0000000000000000000000000000000000000000000000000000000000000003":"0x0000000000000000000000000000000000000000000000000000000000000004"}}
"#;

        let collector = parse_accounts(&input[..], EtlConfig::new(None, 128)).unwrap();
        let factory = create_test_provider_factory_with_chain_spec(MAINNET.clone());
        factory.set_storage_settings_cache(StorageSettings::v2());
        let block = 10;

        dump_state(collector, &factory, block).unwrap();

        let provider = factory.provider().unwrap();
        let tx = provider.tx_ref();
        assert_eq!(tx.entries::<tables::PlainAccountState>().unwrap(), 0);
        assert_eq!(tx.entries::<tables::PlainStorageState>().unwrap(), 0);
        assert_eq!(tx.entries::<tables::AccountChangeSets>().unwrap(), 0);
        assert_eq!(tx.entries::<tables::StorageChangeSets>().unwrap(), 0);
        assert_eq!(tx.entries::<tables::HashedAccounts>().unwrap(), 2);
        assert_eq!(tx.entries::<tables::HashedStorages>().unwrap(), 1);

        let address_with_balance = Address::with_last_byte(1);
        let address_with_storage = Address::with_last_byte(2);
        assert_eq!(
            reth_provider::ChangeSetReader::account_block_changeset(&provider, block).unwrap(),
            vec![
                AccountBeforeTx { address: address_with_balance, info: None },
                AccountBeforeTx { address: address_with_storage, info: None }
            ]
        );
        assert_eq!(
            reth_provider::StorageChangeSetReader::storage_changeset(&provider, block).unwrap(),
            vec![(
                BlockNumberAddress((block, address_with_storage)),
                StorageEntry { key: storage_key, value: U256::ZERO }
            )]
        );

        let rocksdb = factory.rocksdb_provider();
        let accounts = rocksdb
            .iter::<tables::AccountsHistory>()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let storages = rocksdb
            .iter::<tables::StoragesHistory>()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();

        assert_eq!(
            accounts,
            vec![
                (
                    ShardedKey::new(address_with_balance, u64::MAX),
                    IntegerList::new([block]).unwrap()
                ),
                (
                    ShardedKey::new(address_with_storage, u64::MAX),
                    IntegerList::new([block]).unwrap()
                )
            ]
        );
        assert_eq!(
            storages,
            vec![(
                StorageShardedKey::new(address_with_storage, storage_key, u64::MAX),
                IntegerList::new([block]).unwrap()
            )]
        );
    }

    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), test)]
    fn dump_state_v2_resets_presnapshot_changeset_static_files() {
        let storage_key = B256::with_last_byte(3);
        let input = br#"{"address":"0x0000000000000000000000000000000000000002","balance":"0x0","storage":{"0x0000000000000000000000000000000000000000000000000000000000000003":"0x0000000000000000000000000000000000000000000000000000000000000004"}}
"#;

        let collector = parse_accounts(&input[..], EtlConfig::new(None, 128)).unwrap();
        let factory = create_test_provider_factory_with_chain_spec(MAINNET.clone());
        factory.set_storage_settings_cache(StorageSettings::v2());
        let static_files = factory.static_file_provider();

        {
            let mut writer =
                static_files.get_writer(0, StaticFileSegment::AccountChangeSets).unwrap();
            writer.append_account_changeset(Vec::new(), 0).unwrap();
        }
        {
            let mut writer =
                static_files.get_writer(0, StaticFileSegment::StorageChangeSets).unwrap();
            writer.append_storage_changeset(Vec::new(), 0).unwrap();
        }
        static_files.commit().unwrap();

        let block = 500_010;
        dump_state(collector, &factory, block).unwrap();
        static_files.initialize_index().unwrap();

        let provider = factory.provider().unwrap();
        let address = Address::with_last_byte(2);
        assert!(reth_provider::ChangeSetReader::account_block_changeset(&provider, 5)
            .unwrap()
            .is_empty());
        assert!(reth_provider::StorageChangeSetReader::storage_changeset(&provider, 5)
            .unwrap()
            .is_empty());

        let account_file_start =
            static_files.find_fixed_range(StaticFileSegment::AccountChangeSets, block).start();
        let storage_file_start =
            static_files.find_fixed_range(StaticFileSegment::StorageChangeSets, block).start();
        assert_eq!(account_file_start, 500_000);
        assert_eq!(storage_file_start, 500_000);
        assert!(reth_provider::ChangeSetReader::account_block_changeset(
            &provider,
            account_file_start
        )
        .unwrap()
        .is_empty());
        assert!(reth_provider::StorageChangeSetReader::storage_changeset(
            &provider,
            storage_file_start
        )
        .unwrap()
        .is_empty());

        assert_eq!(
            reth_provider::ChangeSetReader::account_block_changeset(&provider, block).unwrap(),
            vec![AccountBeforeTx { address, info: None }]
        );
        assert_eq!(
            reth_provider::StorageChangeSetReader::storage_changeset(&provider, block).unwrap(),
            vec![(
                BlockNumberAddress((block, address)),
                StorageEntry { key: storage_key, value: U256::ZERO }
            )]
        );

        let account_offsets = static_files
            .get_segment_provider_for_block(StaticFileSegment::AccountChangeSets, block, None)
            .unwrap()
            .read_changeset_offsets()
            .unwrap()
            .unwrap();
        let storage_offsets = static_files
            .get_segment_provider_for_block(StaticFileSegment::StorageChangeSets, block, None)
            .unwrap()
            .read_changeset_offsets()
            .unwrap()
            .unwrap();
        assert_eq!(account_offsets.len() as u64, block - account_file_start + 1);
        assert_eq!(storage_offsets.len() as u64, block - storage_file_start + 1);
    }

    /// Imports a state dump over a database whose genesis alloc already holds state, as
    /// `init-state --without-evm` does, and checks the result is the genesis state overlaid by the
    /// dump: dump accounts replace their account fields, each dump slot replaces the same genesis
    /// slot (a zero value deletes it), and genesis accounts and slots the dump omits survive.
    /// Replaced genesis accounts and slots keep their history.
    fn assert_dump_state_overlays_genesis_state(settings: StorageSettings) {
        let dump_only = Address::with_last_byte(1);
        let overlapping = Address::with_last_byte(2);
        let no_dump_storage = Address::with_last_byte(3);
        let genesis_only = Address::with_last_byte(4);
        let slot = B256::with_last_byte;
        let val = B256::with_last_byte;

        let genesis_alloc = BTreeMap::from([
            (
                overlapping,
                GenesisAccount {
                    balance: U256::from(1),
                    storage: Some(BTreeMap::from([
                        // Overwritten by the dump.
                        (slot(1), val(0x11)),
                        // Omitted by the dump (unchanged since genesis): must survive.
                        (slot(2), val(0x12)),
                        // Present in the dump with the same value.
                        (slot(4), val(0x14)),
                        // Zeroed by the dump: must be deleted.
                        (slot(6), val(0x16)),
                    ])),
                    ..Default::default()
                },
            ),
            (
                no_dump_storage,
                GenesisAccount {
                    storage: Some(BTreeMap::from([(slot(7), val(0x17))])),
                    ..Default::default()
                },
            ),
            (
                genesis_only,
                GenesisAccount {
                    balance: U256::from(9),
                    storage: Some(BTreeMap::from([(slot(8), val(0x18))])),
                    ..Default::default()
                },
            ),
        ]);
        let dump_alloc = BTreeMap::from([
            (
                dump_only,
                GenesisAccount {
                    balance: U256::from(5),
                    code: Some(invalid_designator_code()),
                    storage: Some(BTreeMap::from([(slot(5), val(0x25))])),
                    ..Default::default()
                },
            ),
            (
                overlapping,
                GenesisAccount {
                    balance: U256::from(2),
                    storage: Some(BTreeMap::from([
                        (slot(1), val(0x21)),
                        (slot(3), val(0x23)),
                        (slot(4), val(0x14)),
                        (slot(6), B256::ZERO),
                    ])),
                    ..Default::default()
                },
            ),
            // In the dump without storage: its genesis slot is not listed, so it stays.
            (no_dump_storage, GenesisAccount { balance: U256::from(3), ..Default::default() }),
        ]);

        // Genesis overlaid by the dump.
        let mut expected_alloc = genesis_alloc.clone();
        for (address, account) in &dump_alloc {
            let mut storage =
                genesis_alloc.get(address).and_then(|a| a.storage.clone()).unwrap_or_default();
            for (key, value) in account.storage.iter().flatten() {
                if value.is_zero() {
                    storage.remove(key);
                } else {
                    storage.insert(*key, *value);
                }
            }
            expected_alloc.insert(
                *address,
                GenesisAccount {
                    storage: (!storage.is_empty()).then_some(storage),
                    ..account.clone()
                },
            );
        }
        let expected_state_root = reth_trie::root::state_root_ref_unhashed(&expected_alloc);

        let chain_spec = Arc::new(ChainSpec {
            chain: Chain::from_id(1),
            genesis: Genesis { alloc: genesis_alloc, ..Default::default() },
            hardforks: Default::default(),
            paris_block_and_final_difficulty: None,
            deposit_contract: None,
            ..Default::default()
        });
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis_with_settings(&factory, settings).unwrap();
        factory.set_storage_settings_cache(settings);

        let input = dump_alloc
            .iter()
            .map(|(address, account)| {
                serde_json::to_string(&GenesisAccountWithAddress {
                    genesis_account: account.clone(),
                    address: *address,
                })
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");
        let collector = parse_accounts(input.as_bytes(), EtlConfig::new(None, 128)).unwrap();
        dump_state(collector, &factory, 10).unwrap();

        let storage_of = |address: &Address| -> Vec<(B256, U256)> {
            expected_alloc[address]
                .storage
                .iter()
                .flatten()
                .map(|(key, value)| (*key, U256::from_be_bytes(value.0)))
                .collect()
        };

        {
            let provider = factory.provider().unwrap();
            let tx = provider.tx_ref();

            let hashed_storage =
                collect_table_entries::<DatabaseEnv, tables::HashedStorages>(tx).unwrap();
            for address in expected_alloc.keys() {
                let mut expected = storage_of(address)
                    .into_iter()
                    .map(|(key, value)| {
                        (keccak256(address), StorageEntry { key: keccak256(key), value })
                    })
                    .collect::<Vec<_>>();
                expected.sort_by_key(|(_, entry)| entry.key);
                let actual = hashed_storage
                    .iter()
                    .filter(|(hashed_address, _)| *hashed_address == keccak256(address))
                    .copied()
                    .collect::<Vec<_>>();
                assert_eq!(actual, expected, "hashed storage of {address}");
            }
            let expected_slots = expected_alloc.keys().map(|a| storage_of(a).len()).sum::<usize>();
            assert_eq!(hashed_storage.len(), expected_slots);

            let hashed_accounts =
                collect_table_entries::<DatabaseEnv, tables::HashedAccounts>(tx).unwrap();
            assert_eq!(hashed_accounts.len(), expected_alloc.len());

            let plain_storage =
                collect_table_entries::<DatabaseEnv, tables::PlainStorageState>(tx).unwrap();
            if settings.storage_v2 {
                assert!(plain_storage.is_empty());
            } else {
                let expected = expected_alloc
                    .keys()
                    .flat_map(|address| {
                        storage_of(address)
                            .into_iter()
                            .map(|(key, value)| (*address, StorageEntry { key, value }))
                    })
                    .collect::<Vec<_>>();
                assert_eq!(plain_storage, expected);
            }
        }
        assert_account_code(&factory, dump_only, &invalid_designator_code(), true);

        // Replaced accounts and slots keep their genesis values as change set pre-images and their
        // genesis block in history.
        {
            let provider = factory.provider().unwrap();
            let genesis_account =
                |balance| Some(Account { balance: U256::from(balance), ..Default::default() });
            assert_eq!(
                reth_provider::ChangeSetReader::account_block_changeset(&provider, 10).unwrap(),
                vec![
                    AccountBeforeTx { address: dump_only, info: None },
                    AccountBeforeTx { address: overlapping, info: genesis_account(1) },
                    AccountBeforeTx { address: no_dump_storage, info: genesis_account(0) },
                ]
            );
            let pre_image = |address, key, value: B256| {
                (
                    BlockNumberAddress((10, address)),
                    StorageEntry { key: slot(key), value: U256::from_be_bytes(value.0) },
                )
            };
            assert_eq!(
                reth_provider::StorageChangeSetReader::storage_changeset(&provider, 10).unwrap(),
                vec![
                    pre_image(dump_only, 5, B256::ZERO),
                    pre_image(overlapping, 1, val(0x11)),
                    pre_image(overlapping, 3, B256::ZERO),
                    pre_image(overlapping, 4, val(0x14)),
                    pre_image(overlapping, 6, val(0x16)),
                ]
            );

            let (accounts_history, storages_history) = if settings.storage_v2 {
                let rocksdb = factory.rocksdb_provider();
                (
                    rocksdb
                        .iter::<tables::AccountsHistory>()
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap(),
                    rocksdb
                        .iter::<tables::StoragesHistory>()
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap(),
                )
            } else {
                let tx = provider.tx_ref();
                (
                    collect_table_entries::<DatabaseEnv, tables::AccountsHistory>(tx).unwrap(),
                    collect_table_entries::<DatabaseEnv, tables::StoragesHistory>(tx).unwrap(),
                )
            };
            let blocks = |blocks: &[u64]| IntegerList::new(blocks.iter().copied()).unwrap();
            assert_eq!(
                accounts_history,
                vec![
                    (ShardedKey::new(dump_only, u64::MAX), blocks(&[10])),
                    (ShardedKey::new(overlapping, u64::MAX), blocks(&[0, 10])),
                    (ShardedKey::new(no_dump_storage, u64::MAX), blocks(&[0, 10])),
                    (ShardedKey::new(genesis_only, u64::MAX), blocks(&[0])),
                ]
            );
            let slot_history = |address, key, list: &[u64]| {
                (StorageShardedKey::new(address, slot(key), u64::MAX), blocks(list))
            };
            assert_eq!(
                storages_history,
                vec![
                    slot_history(dump_only, 5, &[10]),
                    slot_history(overlapping, 1, &[0, 10]),
                    slot_history(overlapping, 2, &[0]),
                    slot_history(overlapping, 3, &[10]),
                    slot_history(overlapping, 4, &[0, 10]),
                    slot_history(overlapping, 6, &[0, 10]),
                    slot_history(no_dump_storage, 7, &[0]),
                    slot_history(genesis_only, 8, &[0]),
                ]
            );
        }

        {
            let provider_rw = factory.database_provider_rw().unwrap();
            provider_rw.tx_ref().clear::<tables::AccountsTrie>().unwrap();
            provider_rw.tx_ref().clear::<tables::StoragesTrie>().unwrap();
            provider_rw.commit().unwrap();
        }
        assert_eq!(compute_state_root_chunked(&factory).unwrap(), expected_state_root);
    }

    #[test]
    fn dump_state_overlays_genesis_state_v1() {
        assert_dump_state_overlays_genesis_state(StorageSettings::v1());
    }

    #[test]
    fn dump_state_overlays_genesis_state_v2() {
        assert_dump_state_overlays_genesis_state(StorageSettings::v2());
    }

    #[test]
    fn dump_state_appends_hashed_storage_in_hashed_slot_order() {
        // Address 3 hashes below address 2, so its storage is appended before the storage written
        // first. Slot 0 holds zero and gets no entry.
        let storage = (0..2_000u64)
            .map(|slot| (B256::from(U256::from(slot)), B256::from(U256::from(slot))))
            .collect::<BTreeMap<_, _>>();
        let addresses = [2, 3].map(Address::with_last_byte);
        let input = addresses
            .map(|address| {
                let genesis_account =
                    GenesisAccount { storage: Some(storage.clone()), ..Default::default() };
                serde_json::to_string(&GenesisAccountWithAddress { genesis_account, address })
                    .unwrap()
            })
            .join("\n");
        let mut expected = addresses
            .iter()
            .flat_map(|address| {
                (1..2_000u64).map(move |slot| {
                    let key = keccak256(B256::from(U256::from(slot)));
                    (keccak256(address), StorageEntry { key, value: U256::from(slot) })
                })
            })
            .collect::<Vec<_>>();
        expected.sort_by_key(|(hashed_address, entry)| (*hashed_address, entry.key));

        for settings in [StorageSettings::v1(), StorageSettings::v2()] {
            let collector = parse_accounts(input.as_bytes(), EtlConfig::new(None, 128)).unwrap();
            let factory = create_test_provider_factory_with_chain_spec(MAINNET.clone());
            factory.set_storage_settings_cache(settings);
            dump_state(collector, &factory, 10).unwrap();

            let provider = factory.provider().unwrap();
            let stored =
                collect_table_entries::<DatabaseEnv, tables::HashedStorages>(provider.tx_ref())
                    .unwrap();
            assert_eq!(stored, expected, "{settings:?}");
        }
    }

    /// A genesis at a block that is not the start of a static file range, as on chains that
    /// start from carried-over state.
    const UNALIGNED_GENESIS: u64 = 500_010;

    /// Initializes a v2 genesis at [`UNALIGNED_GENESIS`] with an empty alloc, as for a chain whose
    /// state is imported with `init-state`.
    fn init_unaligned_v2_genesis() -> ProviderFactory<MockNodeTypesWithDB> {
        let genesis = Genesis {
            number: Some(UNALIGNED_GENESIS),
            alloc: Default::default(),
            ..MAINNET.genesis.clone()
        };
        let factory = create_test_provider_factory_with_chain_spec(Arc::new(
            reth_chainspec::ChainSpecBuilder::mainnet().genesis(genesis).build(),
        ));
        init_genesis_with_settings_and_validate(&factory, StorageSettings::v2(), false).unwrap();
        factory
    }

    /// Reopens the factory's static files as a later process does: a fresh provider on the same
    /// directory, with its index rebuilt from disk and no cached writers.
    fn reopen_static_files(
        factory: &ProviderFactory<MockNodeTypesWithDB>,
    ) -> reth_provider::providers::StaticFileProvider<
        <ProviderFactory<MockNodeTypesWithDB> as reth_provider::NodePrimitivesProvider>::Primitives,
    > {
        reth_provider::providers::StaticFileProviderBuilder::read_write(
            factory.static_file_provider().directory(),
        )
        .with_genesis_block_number(UNALIGNED_GENESIS)
        .build()
        .unwrap()
    }

    #[test]
    fn init_genesis_v2_unaligned_changeset_writers_resume_after_reopen() {
        let factory = init_unaligned_v2_genesis();
        let static_files = reopen_static_files(&factory);
        for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets]
        {
            let writer = static_files.latest_writer(segment).unwrap();
            assert_eq!(writer.next_block_number(), UNALIGNED_GENESIS + 1, "{segment}");
        }
    }

    #[test]
    fn dump_state_v2_at_unaligned_genesis_replaces_empty_genesis_changeset() {
        let storage_key = B256::with_last_byte(3);
        let input = br#"{"address":"0x0000000000000000000000000000000000000002","balance":"0x5","storage":{"0x0000000000000000000000000000000000000000000000000000000000000003":"0x0000000000000000000000000000000000000000000000000000000000000004"}}
"#;
        let factory = init_unaligned_v2_genesis();
        let collector = parse_accounts(&input[..], EtlConfig::new(None, 128)).unwrap();
        dump_state(collector, &factory, UNALIGNED_GENESIS).unwrap();

        let static_files = factory.static_file_provider();
        static_files.initialize_index().unwrap();
        let provider = factory.provider().unwrap();
        let address = Address::with_last_byte(2);
        assert_eq!(
            reth_provider::ChangeSetReader::account_block_changeset(&provider, UNALIGNED_GENESIS)
                .unwrap(),
            vec![AccountBeforeTx { address, info: None }]
        );
        assert_eq!(
            reth_provider::StorageChangeSetReader::storage_changeset(&provider, UNALIGNED_GENESIS)
                .unwrap(),
            vec![(
                BlockNumberAddress((UNALIGNED_GENESIS, address)),
                StorageEntry { key: storage_key, value: U256::ZERO }
            )]
        );
        for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets]
        {
            assert_eq!(
                static_files.get_lowest_range_start(segment),
                Some(UNALIGNED_GENESIS),
                "{segment}"
            );
            let writer = static_files.latest_writer(segment).unwrap();
            assert_eq!(writer.next_block_number(), UNALIGNED_GENESIS + 1, "{segment}");
        }
    }

    #[test]
    fn init_state_v2_rejects_import_at_existing_non_genesis_changeset_tip() {
        let factory = init_unaligned_v2_genesis();
        let block = UNALIGNED_GENESIS + 1;
        let static_files = factory.static_file_provider();
        let change = AccountBeforeTx {
            address: Address::with_last_byte(7),
            info: Some(Account { balance: U256::from(5), ..Default::default() }),
        };
        {
            let mut writer =
                static_files.latest_writer(StaticFileSegment::AccountChangeSets).unwrap();
            writer.append_account_changeset(vec![change.clone()], block).unwrap();
            writer.commit().unwrap();
        }
        let header = alloy_consensus::Header {
            number: block,
            state_root: alloy_consensus::EMPTY_ROOT_HASH,
            ..Default::default()
        };
        {
            let mut writer = static_files.latest_writer(StaticFileSegment::Headers).unwrap();
            writer.append_header(&header, &header.hash_slow()).unwrap();
            writer.commit().unwrap();
        }

        let dump = serde_json::to_vec(&StateRoot { root: header.state_root }).unwrap();
        let result = init_from_state_dump(&dump[..], &factory, EtlConfig::new(None, 128));
        assert!(matches!(
            result.unwrap_err().downcast_ref::<ProviderError>(),
            Some(ProviderError::UnexpectedStaticFileBlockNumber(
                StaticFileSegment::AccountChangeSets,
                _,
                _
            ))
        ));
        assert_eq!(
            reth_provider::ChangeSetReader::account_block_changeset(&static_files, block).unwrap(),
            vec![change]
        );
    }

    #[test]
    fn dump_state_v2_validates_both_genesis_changeset_segments_before_resetting() {
        let factory = init_unaligned_v2_genesis();
        let static_files = factory.static_file_provider();
        let storage_segment = StaticFileSegment::StorageChangeSets;
        static_files.delete_segment(storage_segment).unwrap();
        let address = Address::with_last_byte(2);
        let key = B256::with_last_byte(3);
        let value = U256::from(4);
        {
            let mut writer = static_files.get_writer(UNALIGNED_GENESIS, storage_segment).unwrap();
            writer.user_header_mut().set_expected_block_start(UNALIGNED_GENESIS);
            writer
                .append_storage_changeset(
                    vec![StorageBeforeTx { address, key, value }],
                    UNALIGNED_GENESIS,
                )
                .unwrap();
            writer.commit().unwrap();
        }

        let collector = parse_accounts(&[][..], EtlConfig::new(None, 128)).unwrap();
        let result = dump_state(collector, &factory, UNALIGNED_GENESIS);
        assert!(matches!(
            result.unwrap_err().downcast_ref::<ProviderError>(),
            Some(ProviderError::UnexpectedStaticFileBlockNumber(
                StaticFileSegment::StorageChangeSets,
                _,
                _
            ))
        ));
        assert_eq!(
            static_files.get_lowest_range_start(StaticFileSegment::AccountChangeSets),
            Some(UNALIGNED_GENESIS)
        );
        assert_eq!(
            reth_provider::StorageChangeSetReader::storage_changeset(
                &static_files,
                UNALIGNED_GENESIS
            )
            .unwrap(),
            vec![(BlockNumberAddress((UNALIGNED_GENESIS, address)), StorageEntry { key, value })]
        );
    }

    /// Rolls changesets back to the genesis block after a reopen, as a reorg does, through the
    /// first file, whose start is the genesis block rather than its range start.
    #[test]
    fn init_genesis_v2_unaligned_changesets_unwind_to_genesis_after_reopen() {
        let factory = init_unaligned_v2_genesis();
        let segment = StaticFileSegment::AccountChangeSets;
        let address = Address::with_last_byte(7);
        {
            let static_files = factory.static_file_provider();
            let mut writer = static_files.latest_writer(segment).unwrap();
            for block in UNALIGNED_GENESIS + 1..=UNALIGNED_GENESIS + 3 {
                writer
                    .append_account_changeset(vec![AccountBeforeTx { address, info: None }], block)
                    .unwrap();
            }
            writer.commit().unwrap();
        }

        let static_files = reopen_static_files(&factory);
        assert_eq!(
            static_files.get_highest_static_file_block(segment),
            Some(UNALIGNED_GENESIS + 3)
        );
        {
            let mut writer = static_files.latest_writer(segment).unwrap();
            writer.prune_account_changesets(UNALIGNED_GENESIS).unwrap();
            writer.commit().unwrap();
        }
        assert_eq!(static_files.get_highest_static_file_block(segment), Some(UNALIGNED_GENESIS));

        // The chain continues from genesis as if the rolled-back blocks had never existed.
        {
            let mut writer = static_files.latest_writer(segment).unwrap();
            assert_eq!(writer.next_block_number(), UNALIGNED_GENESIS + 1);
            writer
                .append_account_changeset(
                    vec![AccountBeforeTx { address, info: None }],
                    UNALIGNED_GENESIS + 1,
                )
                .unwrap();
            writer.commit().unwrap();
        }
        assert_eq!(
            static_files.get_highest_static_file_block(segment),
            Some(UNALIGNED_GENESIS + 1)
        );
    }

    #[test]
    fn success_init_genesis_mainnet() {
        let genesis_hash =
            init_genesis(&create_test_provider_factory_with_chain_spec(MAINNET.clone())).unwrap();

        // actual, expected
        assert_eq!(genesis_hash, MAINNET_GENESIS_HASH);
    }

    #[test]
    fn success_init_genesis_sepolia() {
        let genesis_hash =
            init_genesis(&create_test_provider_factory_with_chain_spec(SEPOLIA.clone())).unwrap();

        // actual, expected
        assert_eq!(genesis_hash, SEPOLIA_GENESIS_HASH);
    }

    #[test]
    fn success_init_genesis_holesky() {
        let genesis_hash =
            init_genesis(&create_test_provider_factory_with_chain_spec(HOLESKY.clone())).unwrap();

        // actual, expected
        assert_eq!(genesis_hash, HOLESKY_GENESIS_HASH);
    }

    #[test]
    fn fail_init_inconsistent_db() {
        let factory = create_test_provider_factory_with_chain_spec(SEPOLIA.clone());
        let static_file_provider = factory.static_file_provider();
        let rocksdb_provider = factory.rocksdb_provider();
        init_genesis(&factory).unwrap();

        // Try to init db with a different genesis block
        let genesis_hash = init_genesis(
            &ProviderFactory::<MockNodeTypesWithDB>::new(
                factory.into_db(),
                MAINNET.clone(),
                static_file_provider,
                rocksdb_provider,
                OverlayManager::default(),
                reth_tasks::Runtime::test(),
            )
            .unwrap(),
        );

        assert!(matches!(
            genesis_hash.unwrap_err(),
            InitStorageError::GenesisHashMismatch {
                chainspec_hash: MAINNET_GENESIS_HASH,
                storage_hash: SEPOLIA_GENESIS_HASH
            }
        ))
    }

    #[test]
    fn skip_genesis_hash_validation_accepts_mismatched_db() {
        let factory = create_test_provider_factory_with_chain_spec(SEPOLIA.clone());
        let static_file_provider = factory.static_file_provider();
        let rocksdb_provider = factory.rocksdb_provider();
        init_genesis(&factory).unwrap();

        let result = init_genesis_with_settings_and_validate(
            &ProviderFactory::<MockNodeTypesWithDB>::new(
                factory.into_db(),
                MAINNET.clone(),
                static_file_provider,
                rocksdb_provider,
                OverlayManager::default(),
                reth_tasks::Runtime::test(),
            )
            .unwrap(),
            StorageSettings::base(),
            false,
        );

        let returned = result.expect("skip_genesis_validation should suppress mismatch error");
        assert_eq!(
            returned, SEPOLIA_GENESIS_HASH,
            "bypass returns the DB-resident hash, not the chainspec hash",
        );
    }

    #[test]
    fn init_genesis_history() {
        let address_with_balance = Address::with_last_byte(1);
        let address_with_storage = Address::with_last_byte(2);
        let storage_key = B256::with_last_byte(1);
        let chain_spec = Arc::new(ChainSpec {
            chain: Chain::from_id(1),
            genesis: Genesis {
                alloc: BTreeMap::from([
                    (
                        address_with_balance,
                        GenesisAccount { balance: U256::ONE, ..Default::default() },
                    ),
                    (
                        address_with_storage,
                        GenesisAccount {
                            storage: Some(BTreeMap::from([(storage_key, B256::random())])),
                            ..Default::default()
                        },
                    ),
                ]),
                ..Default::default()
            },
            hardforks: Default::default(),
            paris_block_and_final_difficulty: None,
            deposit_contract: None,
            ..Default::default()
        });

        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();

        let expected_accounts = vec![
            (ShardedKey::new(address_with_balance, u64::MAX), IntegerList::new([0]).unwrap()),
            (ShardedKey::new(address_with_storage, u64::MAX), IntegerList::new([0]).unwrap()),
        ];
        let expected_storages = vec![(
            StorageShardedKey::new(address_with_storage, storage_key, u64::MAX),
            IntegerList::new([0]).unwrap(),
        )];

        let collect_from_mdbx = |factory: &ProviderFactory<MockNodeTypesWithDB>| {
            let provider = factory.provider().unwrap();
            let tx = provider.tx_ref();
            (
                collect_table_entries::<DatabaseEnv, tables::AccountsHistory>(tx).unwrap(),
                collect_table_entries::<DatabaseEnv, tables::StoragesHistory>(tx).unwrap(),
            )
        };

        {
            let settings = factory.cached_storage_settings();
            let rocksdb = factory.rocksdb_provider();

            let collect_rocksdb = |rocksdb: &reth_provider::providers::RocksDBProvider| {
                (
                    rocksdb
                        .iter::<tables::AccountsHistory>()
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap(),
                    rocksdb
                        .iter::<tables::StoragesHistory>()
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap(),
                )
            };

            let (accounts, storages) = if settings.storage_v2 {
                collect_rocksdb(&rocksdb)
            } else {
                collect_from_mdbx(&factory)
            };
            assert_eq!(accounts, expected_accounts);
            assert_eq!(storages, expected_storages);
        }
    }

    #[test]
    fn warn_storage_settings_mismatch() {
        let factory = create_test_provider_factory_with_chain_spec(MAINNET.clone());
        init_genesis_with_settings(&factory, StorageSettings::v1()).unwrap();

        // Request different settings - should warn but succeed
        let result = init_genesis_with_settings(&factory, StorageSettings::v2());

        // Should succeed (warning is logged, not an error)
        assert!(result.is_ok());
    }

    #[test]
    fn allow_same_storage_settings() {
        let factory = create_test_provider_factory_with_chain_spec(MAINNET.clone());
        let settings = StorageSettings::v2();
        init_genesis_with_settings(&factory, settings).unwrap();

        let result = init_genesis_with_settings(&factory, settings);

        assert!(result.is_ok());
    }

    /// Code that starts with the EIP-7702 magic but is not a valid designator, as its version is
    /// unknown.
    fn invalid_designator_code() -> Bytes {
        [EIP7702_MAGIC_BYTES, &[EIP7702_VERSION + 1], Address::repeat_byte(0xaa).as_slice()]
            .concat()
            .into()
    }

    /// A valid EIP-7702 designator.
    fn valid_designator_code() -> Bytes {
        [EIP7702_MAGIC_BYTES, &[EIP7702_VERSION], Address::repeat_byte(0xbb).as_slice()]
            .concat()
            .into()
    }

    /// Reads the code of `address` back from the database and checks its bytes and kind.
    fn assert_account_code(
        factory: &ProviderFactory<MockNodeTypesWithDB>,
        address: Address,
        code: &Bytes,
        is_legacy: bool,
    ) {
        let bytecode =
            reth_provider::StateProvider::account_code(&factory.latest().unwrap(), &address)
                .unwrap()
                .unwrap();
        assert_eq!(bytecode.original_bytes(), *code);
        assert_eq!(bytecode.is_legacy(), is_legacy);
    }

    #[test]
    fn init_genesis_keeps_invalid_eip7702_designator_code() {
        let invalid = Address::with_last_byte(1);
        let valid = Address::with_last_byte(2);
        let chain_spec = Arc::new(ChainSpec {
            chain: Chain::from_id(1),
            genesis: Genesis {
                alloc: BTreeMap::from([
                    (
                        invalid,
                        GenesisAccount {
                            code: Some(invalid_designator_code()),
                            ..Default::default()
                        },
                    ),
                    (
                        valid,
                        GenesisAccount {
                            code: Some(valid_designator_code()),
                            ..Default::default()
                        },
                    ),
                ]),
                ..Default::default()
            },
            hardforks: Default::default(),
            paris_block_and_final_difficulty: None,
            deposit_contract: None,
            ..Default::default()
        });

        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();

        assert_account_code(&factory, invalid, &invalid_designator_code(), true);
        assert_account_code(&factory, valid, &valid_designator_code(), false);
    }
}
