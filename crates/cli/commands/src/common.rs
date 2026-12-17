//! Contains common `reth` arguments

pub use reth_primitives_traits::header::HeaderMut;

use alloy_primitives::B256;
use clap::Parser;
use eyre::WrapErr;
use reth_chainspec::EthChainSpec;
use reth_cli::chainspec::ChainSpecParser;
use reth_concurrency::_async::time::sleep;
use reth_config::{config::EtlConfig, Config};
use reth_consensus::noop::NoopConsensus;
use reth_db::{init_db, open_db_read_only, DatabaseEnv};
use reth_db_common::init::init_genesis_with_settings;
use reth_downloaders::{bodies::noop::NoopBodiesDownloader, headers::noop::NoopHeaderDownloader};
use reth_eth_wire::NetPrimitivesFor;
use reth_evm::{noop::NoopEvmConfig, ConfigureEvm};
use reth_network::NetworkEventListenerProvider;
use reth_node_api::FullNodeTypesAdapter;
use reth_node_builder::{
    Node, NodeComponents, NodeComponentsBuilder, NodeTypes, NodeTypesWithDBAdapter,
};
use reth_node_core::{
    args::{DatabaseArgs, DatadirArgs, StaticFilesArgs, StorageArgs},
    dirs::{ChainPath, DataDirPath},
};
use reth_provider::{
    providers::{
        BlockchainProvider, NodeTypesForProvider, RocksDBProvider, StaticFileProvider,
        StaticFileProviderBuilder,
    },
    BalStoreHandle, ProviderFactory, RocksDBBalStore, StaticFileProviderFactory, StorageSettings,
};
use reth_stages::{
    sets::DefaultStages,
    stages::{EraImportSource, EraStage},
    Pipeline, PipelineTarget, StageId, StageSet,
};
use reth_static_file::StaticFileProducer;
use reth_storage_overlay::OverlayManager;
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::watch;
use tracing::{debug, info, warn};

/// Struct to hold config and datadir paths
#[derive(Debug, Parser)]
pub struct EnvironmentArgs<C: ChainSpecParser> {
    /// Parameters for datadir configuration
    #[command(flatten)]
    pub datadir: DatadirArgs,

    /// The path to the configuration file to use.
    #[arg(long, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// The chain this node is running.
    ///
    /// Possible values are either a built-in chain or the path to a chain specification file.
    #[arg(
        long,
        value_name = "CHAIN_OR_PATH",
        long_help = C::help_message(),
        default_value = C::default_value(),
        value_parser = C::parser(),
        global = true
    )]
    pub chain: Arc<C::ChainSpec>,

    /// All database related arguments
    #[command(flatten)]
    pub db: DatabaseArgs,

    /// All static files related arguments
    #[command(flatten)]
    pub static_files: StaticFilesArgs,

    /// Storage mode configuration (v2 vs v1/legacy)
    #[command(flatten)]
    pub storage: StorageArgs,
}

impl<C: ChainSpecParser> EnvironmentArgs<C> {
    /// Returns the storage settings for new database initialization.
    ///
    /// Determined by the `--storage.v2` flag (defaults to `true`).
    /// Existing databases retain whatever settings are persisted in their
    /// metadata (checked during genesis init).
    pub fn storage_settings(&self) -> StorageSettings {
        self.storage.storage_settings()
    }

    /// Initializes environment according to [`AccessRights`] and returns an instance of
    /// [`Environment`].
    ///
    /// The provided `runtime` is used for parallel storage I/O.
    pub fn init<N: CliNodeTypes>(
        &self,
        access: AccessRights,
        runtime: reth_tasks::Runtime,
    ) -> eyre::Result<Environment<N>>
    where
        C: ChainSpecParser<ChainSpec = N::ChainSpec>,
    {
        let data_dir = self.datadir.clone().resolve_datadir(self.chain.chain());
        let db_path = data_dir.db();
        let sf_path = data_dir.static_files();
        let rocksdb_path = data_dir.rocksdb();

        if access.is_read_write() {
            reth_fs_util::create_dir_all(&db_path)?;
            reth_fs_util::create_dir_all(&sf_path)?;
            reth_fs_util::create_dir_all(&rocksdb_path)?;
        }

        let config_path = self.config.clone().unwrap_or_else(|| data_dir.config());

        let mut config = Config::from_path(&config_path)
            .wrap_err_with(|| format!("Could not load config file {config_path:?}"))?;
        config.static_files = self.static_files.merge_with_config(config.static_files, false);
        config.static_files.validate()?;
        config.prune.validate()?;

        // Make sure ETL doesn't default to /tmp/, but to whatever datadir is set to
        if config.stages.etl.dir.is_none() {
            config.stages.etl.dir = Some(EtlConfig::from_datadir(data_dir.data_dir()));
        }
        if config.stages.era.folder.is_none() {
            config.stages.era = config.stages.era.with_datadir(data_dir.data_dir());
        }

        info!(target: "reth::cli", ?db_path, ?sf_path, "Opening storage");
        let genesis_block_number = self.chain.genesis().number.unwrap_or_default();
        let (db, sf_builder) = match access {
            AccessRights::RW | AccessRights::RwInconsistent => (
                init_db(db_path, self.db.database_args())?,
                StaticFileProviderBuilder::read_write(sf_path),
            ),
            AccessRights::RO | AccessRights::RoInconsistent => (
                open_db_read_only(&db_path, self.db.database_args())?,
                StaticFileProviderBuilder::read_only(sf_path),
            ),
        };
        let blocks_per_file = if access.is_read_write() {
            config.static_files.blocks_per_file_with_pruning(config.prune.segments.receipts)
        } else {
            config.static_files.as_blocks_per_file_map()
        };
        let sfp = sf_builder
            .with_metrics()
            .with_blocks_per_file_for_segments(&blocks_per_file)
            .with_genesis_block_number(genesis_block_number)
            .build()?;
        let rocksdb_provider = if !access.is_read_write() && !RocksDBProvider::exists(&rocksdb_path)
        {
            // RocksDB database doesn't exist yet (e.g. datadir restored from a snapshot
            // or created before RocksDB storage). Create an empty one so read-only
            // commands can proceed.
            debug!(target: "reth::cli", ?rocksdb_path, "RocksDB not found, initializing empty database");
            reth_fs_util::create_dir_all(&rocksdb_path)?;
            let mut builder = RocksDBProvider::builder(data_dir.rocksdb())
                .with_default_tables()
                .with_database_log_level(self.db.log_level);
            if let Some(cache_size) = self.db.rocksdb_block_cache_size {
                builder = builder.with_block_cache_size(cache_size);
            }
            builder.build()?
        } else {
            let mut builder = RocksDBProvider::builder(data_dir.rocksdb())
                .with_default_tables()
                .with_database_log_level(self.db.log_level)
                .with_read_only(!access.is_read_write());
            if let Some(cache_size) = self.db.rocksdb_block_cache_size {
                builder = builder.with_block_cache_size(cache_size);
            }
            builder.build()?
        };

        let provider_factory =
            self.create_provider_factory(&config, db, sfp, rocksdb_provider, access, runtime)?;
        if access.is_read_write() {
            debug!(target: "reth::cli", chain=%self.chain.chain(), genesis=?self.chain.genesis_hash(), "Initializing genesis");
            init_genesis_with_settings(&provider_factory, self.storage_settings())?;
        }
        let uses_archive = self.storage_settings().uses_evmdb_archive() ||
            reth_provider::StorageSettingsCache::cached_storage_settings(&provider_factory)
                .uses_evmdb_archive();
        if uses_archive &&
            (access.is_read_write() ||
                data_dir
                    .evmdb_archive()
                    .join(reth_evmdb_archive::ARCHIVE_MANIFEST_FILENAME)
                    .exists())
        {
            let archive =
                reth_evmdb_archive::EvmdbArchiveProvider::open_default(data_dir.evmdb_archive())?;
            provider_factory.set_fast_archive(Some(Arc::new(archive)));
        }

        Ok(Environment { config, provider_factory, data_dir })
    }

    /// Returns a [`ProviderFactory`] after executing consistency checks unless `access` permits
    /// inconsistent storage.
    ///
    /// Checked read-write access heals inconsistencies (including a pipeline unwind), while checked
    /// read-only access warns that the node must be restarted to heal.
    fn create_provider_factory<N: CliNodeTypes>(
        &self,
        config: &Config,
        db: DatabaseEnv,
        static_file_provider: StaticFileProvider<N::Primitives>,
        rocksdb_provider: RocksDBProvider,
        access: AccessRights,
        runtime: reth_tasks::Runtime,
    ) -> eyre::Result<ProviderFactory<NodeTypesWithDBAdapter<N, DatabaseEnv>>>
    where
        C: ChainSpecParser<ChainSpec = N::ChainSpec>,
    {
        let bal_store = self
            .db
            .balstore_cache_size
            .map(|distance| {
                RocksDBBalStore::with_buffer_retention_distance(rocksdb_provider.clone(), distance)
            })
            .unwrap_or_else(|| RocksDBBalStore::new(rocksdb_provider.clone()));
        let bal_store = BalStoreHandle::new(bal_store);
        let factory = ProviderFactory::<NodeTypesWithDBAdapter<N, DatabaseEnv>>::new(
            db,
            self.chain.clone(),
            static_file_provider,
            rocksdb_provider,
            OverlayManager::default(),
            runtime,
        )?
        .with_prune_modes(config.prune.segments.clone())
        .with_minimum_pruning_distance(config.prune.minimum_pruning_distance)
        .with_bal_store(bal_store);

        if matches!(access, AccessRights::RW) {
            factory.recover_staged_import()?;
        }
        // Check for consistency between database and static files.
        if !access.skips_consistency_check() &&
            let Some(unwind_target) = {
                // Unwind waits for readers of the pre-commit state.
                let provider = factory.provider()?;
                factory.static_file_provider().check_consistency(&provider)?
            }
        {
            if factory.db_ref().is_read_only()? {
                warn!(target: "reth::cli", ?unwind_target, "Inconsistent storage. Restart node to heal.");
                return Ok(factory)
            }

            // Highly unlikely to happen, and given its destructive nature, it's better to panic
            // instead.
            assert_ne!(
                unwind_target,
                PipelineTarget::Unwind(0),
                "A static file <> database inconsistency was found that would trigger an unwind to block 0"
            );

            info!(target: "reth::cli", unwind_target = %unwind_target, "Executing an unwind after a failed storage consistency check.");

            let (_tip_tx, tip_rx) = watch::channel(B256::ZERO);

            // Builds and executes an unwind-only pipeline
            let mut pipeline = Pipeline::<NodeTypesWithDBAdapter<N, DatabaseEnv>>::builder()
                .add_stages(
                    DefaultStages::new(
                        factory.clone(),
                        tip_rx,
                        Arc::new(NoopConsensus::default()),
                        NoopHeaderDownloader::default(),
                        NoopBodiesDownloader::default(),
                        NoopEvmConfig::<N::Evm>::default(),
                        config.stages.clone(),
                        config.prune.segments.clone(),
                        None,
                    )
                    .builder()
                    .add_before(
                        EraStage::new(None::<EraImportSource>, config.stages.etl.clone()),
                        StageId::Headers,
                    ),
                )
                .build(
                    factory.clone(),
                    StaticFileProducer::new(factory.clone(), config.prune.segments.clone()),
                );

            // Move all applicable data from database to static files.
            pipeline.move_to_static_files()?;
            pipeline.unwind(unwind_target.unwind_target().expect("should exist"), None)?;
        }

        Ok(factory)
    }
}

/// Environment built from [`EnvironmentArgs`].
#[derive(Debug)]
pub struct Environment<N: NodeTypes> {
    /// Configuration for reth node
    pub config: Config,
    /// Provider factory.
    pub provider_factory: ProviderFactory<NodeTypesWithDBAdapter<N, DatabaseEnv>>,
    /// Datadir path.
    pub data_dir: ChainPath<DataDirPath>,
}

/// Environment access rights.
#[derive(Debug, Copy, Clone)]
pub enum AccessRights {
    /// Read-write access
    RW,
    /// Read-write access with possibly inconsistent data
    RwInconsistent,
    /// Read-only access
    RO,
    /// Read-only access with possibly inconsistent data
    RoInconsistent,
}

impl AccessRights {
    /// Returns `true` if it requires read-write access to the environment.
    pub const fn is_read_write(&self) -> bool {
        matches!(self, Self::RW | Self::RwInconsistent)
    }

    /// Returns `true` if it requires read-only access to the environment with possibly inconsistent
    /// data.
    pub const fn is_read_only_inconsistent(&self) -> bool {
        matches!(self, Self::RoInconsistent)
    }

    /// Returns `true` if storage consistency checks should be skipped.
    pub const fn skips_consistency_check(&self) -> bool {
        matches!(self, Self::RwInconsistent | Self::RoInconsistent)
    }
}

/// Helper alias to satisfy `FullNodeTypes` bound on [`Node`] trait generic.
type FullTypesAdapter<T> = FullNodeTypesAdapter<
    T,
    DatabaseEnv,
    BlockchainProvider<NodeTypesWithDBAdapter<T, DatabaseEnv>>,
>;

/// Helper trait with a common set of requirements for the
/// [`NodeTypes`] in CLI.
pub trait CliNodeTypes: Node<FullTypesAdapter<Self>> + NodeTypesForProvider {
    type Evm: ConfigureEvm<Primitives = Self::Primitives>;
    type NetworkPrimitives: NetPrimitivesFor<Self::Primitives>;
}

impl<N> CliNodeTypes for N
where
    N: Node<FullTypesAdapter<Self>> + NodeTypesForProvider,
{
    type Evm = <<N::ComponentsBuilder as NodeComponentsBuilder<FullTypesAdapter<Self>>>::Components as NodeComponents<FullTypesAdapter<Self>>>::Evm;
    type NetworkPrimitives = <<<N::ComponentsBuilder as NodeComponentsBuilder<FullTypesAdapter<Self>>>::Components as NodeComponents<FullTypesAdapter<Self>>>::Network as NetworkEventListenerProvider>::Primitives;
}

type EvmFor<N> = <<<N as Node<FullTypesAdapter<N>>>::ComponentsBuilder as NodeComponentsBuilder<
    FullTypesAdapter<N>,
>>::Components as NodeComponents<FullTypesAdapter<N>>>::Evm;

type ConsensusFor<N> =
    <<<N as Node<FullTypesAdapter<N>>>::ComponentsBuilder as NodeComponentsBuilder<
        FullTypesAdapter<N>,
    >>::Components as NodeComponents<FullTypesAdapter<N>>>::Consensus;

/// Helper trait aggregating components required for the CLI.
pub trait CliNodeComponents<N: CliNodeTypes>: Send + Sync + 'static {
    /// Returns the configured EVM.
    fn evm_config(&self) -> &EvmFor<N>;
    /// Returns the consensus implementation.
    fn consensus(&self) -> &ConsensusFor<N>;
}

impl<N: CliNodeTypes> CliNodeComponents<N> for (EvmFor<N>, ConsensusFor<N>) {
    fn evm_config(&self) -> &EvmFor<N> {
        &self.0
    }

    fn consensus(&self) -> &ConsensusFor<N> {
        &self.1
    }
}

/// Helper trait alias for an [`FnOnce`] producing [`CliNodeComponents`].
pub trait CliComponentsBuilder<N: CliNodeTypes>:
    FnOnce(Arc<N::ChainSpec>) -> Self::Components + Send + Sync + 'static
{
    type Components: CliNodeComponents<N>;
}

impl<N: CliNodeTypes, F, Comp> CliComponentsBuilder<N> for F
where
    F: FnOnce(Arc<N::ChainSpec>) -> Comp + Send + Sync + 'static,
    Comp: CliNodeComponents<N>,
{
    type Components = Comp;
}

/// The delay before each retry of [`retry`].
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Calls `f` until it succeeds or has failed `max_retries + 1` times, and returns its last result.
///
/// Before each retry, the error is passed to `on_retry` and [`RETRY_DELAY`] elapses.
pub(crate) async fn retry<T, E, Fut>(
    max_retries: usize,
    mut f: impl FnMut() -> Fut,
    on_retry: impl Fn(&E),
) -> Result<T, E>
where
    Fut: Future<Output = Result<T, E>>,
{
    let mut retries = 0;
    loop {
        match f().await {
            Err(err) if retries < max_retries => {
                on_retry(&err);
                retries += 1;
                sleep(RETRY_DELAY).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_ethereum_cli::chainspec::EthereumChainSpecParser;
    use reth_node_ethereum::EthereumNode;
    use std::cell::Cell;

    #[test]
    fn inconsistent_access_rights_skip_consistency_checks() {
        assert!(AccessRights::RwInconsistent.is_read_write());
        assert!(AccessRights::RwInconsistent.skips_consistency_check());
        assert!(!AccessRights::RW.skips_consistency_check());

        assert!(!AccessRights::RoInconsistent.is_read_write());
        assert!(AccessRights::RoInconsistent.is_read_only_inconsistent());
        assert!(AccessRights::RoInconsistent.skips_consistency_check());
        assert!(!AccessRights::RO.skips_consistency_check());
    }

    #[reth_concurrency::test]
    fn init_rejects_prune_distance_below_minimum() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("reth.toml");
        reth_fs_util::write(
            &config_path,
            "[prune.segments]\naccount_history = { distance = 64 }\n",
        )
        .unwrap();
        let args = EnvironmentArgs::<EthereumChainSpecParser>::try_parse_from([
            "reth",
            "--datadir",
            dir.path().to_str().unwrap(),
            "--config",
            config_path.to_str().unwrap(),
        ])
        .unwrap();

        let err =
            args.init::<EthereumNode>(AccessRights::RO, reth_tasks::Runtime::test()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "AccountHistory prune distance 64 is below the minimum pruning distance 10064"
        );
    }

    #[reth_concurrency::test(start_paused = true)]
    async fn retry_stops_at_first_success_or_after_max_retries() {
        let attempts = Cell::new(0);
        let reported = Cell::new(0);
        let fail_until = |succeeds_at| {
            attempts.set(attempts.get() + 1);
            let attempt = attempts.get();
            async move {
                if attempt == succeeds_at {
                    Ok(attempt)
                } else {
                    Err(attempt)
                }
            }
        };
        let on_retry = |_: &i32| reported.set(reported.get() + 1);

        assert_eq!(retry(3, || fail_until(3), on_retry).await, Ok(3));
        assert_eq!(reported.get(), 2);

        attempts.set(0);
        reported.set(0);
        assert_eq!(retry(3, || fail_until(i32::MAX), on_retry).await, Err(4));
        assert_eq!(reported.get(), 3);
    }
}
