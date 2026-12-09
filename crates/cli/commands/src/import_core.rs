//! Core import functionality without CLI dependencies.

use alloy_eips::{eip1898::BlockWithParent, BlockNumHash};
use alloy_primitives::B256;
use futures::{FutureExt, StreamExt};
use reth_config::Config;
use reth_consensus::FullConsensus;
use reth_db_api::{cursor::DbCursorRO, tables, transaction::DbTx};
use reth_downloaders::{
    bodies::bodies::BodiesDownloaderBuilder,
    file_client::{ChunkedFileReader, FileClient, DEFAULT_BYTE_LEN_CHUNK_CHAIN_FILE},
    headers::reverse_headers::ReverseHeadersDownloaderBuilder,
};
use reth_evm::ConfigureEvm;
use reth_node_api::BlockTy;
use reth_node_events::node::NodeEvent;
use reth_provider::{
    metadata::keys::IMPORT_VALID_PREFIX, providers::ProviderNodeTypes, BlockBodyIndicesProvider,
    BlockHashReader, BlockNumReader, DBProvider, DatabaseProviderFactory, HeaderProvider,
    MetadataProvider, MetadataWriter, ProviderError, ProviderFactory, StageCheckpointReader,
};
use reth_prune::PruneModes;
use reth_stages::{
    prelude::*, stages::ExecutionStage, BlockErrorKind, ControlFlow, Pipeline, PipelineError,
    StageError, StageId, StageSet,
};
use reth_static_file::StaticFileProducer;
use serde::{Deserialize, Serialize};
use std::{path::Path, sync::Arc};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

/// Configuration for importing blocks from RLP files.
#[derive(Debug, Clone, Default)]
pub struct ImportConfig {
    /// Disables stages that require state.
    pub no_state: bool,
    /// Chunk byte length to read from file.
    pub chunk_len: Option<u64>,
    /// If true, fail immediately when an invalid block is encountered.
    /// By default (false), the import stops at the last valid block and exits successfully.
    pub fail_on_invalid_block: bool,
}

/// Result of an import operation.
#[derive(Debug)]
pub struct ImportResult {
    /// Total number of blocks decoded from the file.
    pub total_decoded_blocks: usize,
    /// Total number of transactions decoded from the file.
    pub total_decoded_txns: usize,
    /// Total number of blocks imported into the database.
    pub total_imported_blocks: usize,
    /// Total number of transactions imported into the database.
    pub total_imported_txns: usize,
    /// Whether the import was stopped due to an invalid block.
    pub stopped_on_invalid_block: bool,
    /// The block number that was invalid, if any.
    pub bad_block: Option<u64>,
    /// The last valid block number when stopped due to invalid block.
    pub last_valid_block: Option<u64>,
}

impl ImportResult {
    /// Returns true if all blocks and transactions were imported successfully.
    pub fn is_complete(&self) -> bool {
        self.total_decoded_blocks == self.total_imported_blocks &&
            self.total_decoded_txns == self.total_imported_txns
    }

    /// Returns true if the import was successful, considering stop-on-invalid-block mode.
    ///
    /// In stop-on-invalid-block mode, a partial import is considered successful if we
    /// stopped due to an invalid block (leaving the DB at the last valid block).
    pub fn is_successful(&self) -> bool {
        self.is_complete() || self.stopped_on_invalid_block
    }
}

/// Imports blocks from an RLP-encoded file into the database.
///
/// This function reads RLP-encoded blocks from a file in chunks and imports them
/// using the pipeline infrastructure. It's designed to be used both from the CLI
/// and from test code.
pub async fn import_blocks_from_file<N>(
    path: &Path,
    import_config: ImportConfig,
    provider_factory: ProviderFactory<N>,
    config: &Config,
    executor: impl ConfigureEvm<Primitives = N::Primitives> + 'static,
    consensus: Arc<impl FullConsensus<N::Primitives> + 'static>,
    runtime: reth_tasks::Runtime,
) -> eyre::Result<ImportResult>
where
    N: ProviderNodeTypes,
{
    if import_config.no_state {
        info!(target: "reth::import", "Disabled stages requiring state");
    }

    debug!(target: "reth::import",
        chunk_byte_len=import_config.chunk_len.unwrap_or(DEFAULT_BYTE_LEN_CHUNK_CHAIN_FILE),
        "Chunking chain import"
    );

    info!(target: "reth::import", "Consensus engine initialized");

    // open file
    let mut reader = ChunkedFileReader::new(path, import_config.chunk_len).await?;

    let static_file_producer =
        StaticFileProducer::new(provider_factory.clone(), PruneModes::default());

    let build_pipeline = |file_client, no_state| {
        build_import_pipeline_impl(
            config,
            provider_factory.clone(),
            &consensus,
            Arc::new(file_client),
            static_file_producer.clone(),
            no_state,
            executor.clone(),
            runtime.clone(),
        )
    };
    let prepare_replay = |pipeline: &mut Pipeline<N>| {
        pipeline.replace_stage(
            ExecutionStage::from_config(
                executor.clone(),
                consensus.clone(),
                config.stages.execution,
                config.stages.execution_external_clean_threshold(),
            )
            .with_slot_preimage_recovery(),
        )
    };
    let mut stopped_at = None;
    let unwind = provider_factory.pipeline_unwind()?;
    let mut recovery = provider_factory
        .get_metadata(IMPORT_VALID_PREFIX)?
        .map(|bytes| serde_json::from_slice::<ImportRecovery>(&bytes))
        .transpose()?;
    // Recognize an interrupted import from before prefix replay had its own record.
    let legacy_unwind = unwind.as_ref().filter(|unwind| {
        unwind.bad_block.and_then(|bad| bad.checked_sub(1)) == Some(unwind.target) &&
            unwind.stages.iter().any(|id| id == StageId::Headers.as_str())
    });
    if recovery.is_none() &&
        !import_config.fail_on_invalid_block &&
        let Some(unwind) = legacy_unwind &&
        provider_factory
            .get_stage_checkpoint(StageId::Headers)?
            .is_some_and(|cp| cp.block_number >= unwind.target) &&
        provider_factory
            .get_stage_checkpoint(StageId::Bodies)?
            .is_some_and(|cp| cp.block_number >= unwind.target) &&
        let Some(parent) = provider_factory.sealed_header(unwind.target)?
    {
        recovery = Some(ImportRecovery {
            parent: parent.num_hash(),
            rejected: provider_factory.block_hash(unwind.target + 1)?,
            no_state: import_config.no_state,
        });
    }
    if let Some(mut record) = recovery {
        // Older imports could promote this unwind using the flags from a no-state retry.
        if record.no_state &&
            let Some(unwind) = legacy_unwind &&
            unwind.target == record.parent.number &&
            let Some(stage) = StageId::STATE_REQUIRED
                .iter()
                .find(|stage| unwind.stages.iter().any(|id| id == stage.as_str()))
        {
            eyre::ensure!(
                !import_config.no_state,
                "pending unwind requires {stage}; retry import without --no-state"
            );
            record.no_state = false;
        }
        let (mut pipeline, _) = build_pipeline(FileClient::from_blocks([]), record.no_state)?;
        if let Some((bad, error)) =
            record.finish(&provider_factory, &mut pipeline, prepare_replay).await?
        {
            if import_config.fail_on_invalid_block {
                return Err(StageError::Block { block: bad, error }.into())
            }
            stopped_at = Some((bad.block.number, bad.block.number.saturating_sub(1)));
        }
    } else if unwind.is_some() {
        let (mut pipeline, _) =
            build_pipeline(FileClient::from_blocks([]), import_config.no_state)?;
        pipeline.resume_unwind()?;
    }

    let provider = provider_factory.provider()?;
    let init_blocks = provider.tx_ref().entries::<tables::HeaderNumbers>()?;
    // Read from the last stored body, because the header tip can be ahead of the bodies.
    let init_txns = provider
        .tx_ref()
        .cursor_read::<tables::BlockBodyIndices>()?
        .last()?
        .map_or(0, |(_, indices)| indices.next_tx_num());
    let head = provider.last_block_number()?;
    let mut sealed_header =
        provider.sealed_header(head)?.ok_or(ProviderError::HeaderNotFound(head.into()))?;
    drop(provider);

    let mut total_decoded_blocks = 0;
    let mut total_decoded_txns = 0;

    let skip_invalid_blocks = !import_config.fail_on_invalid_block;
    while stopped_at.is_none() &&
        let Some(file_client) = reader
            .next_chunk_with_invalid_block_handling::<BlockTy<N>>(
                consensus.clone(),
                Some(sealed_header.clone()),
                skip_invalid_blocks,
            )
            .await?
    {
        // create a new FileClient from chunk read from file
        info!(target: "reth::import",
            "Importing chain file chunk"
        );

        let Some(tip) = file_client.tip_header().map(|header| header.num_hash()) else {
            debug!(target: "reth::import", "Skipping chain file chunk without valid blocks");
            continue
        };
        info!(target: "reth::import", "Chain file chunk read");

        total_decoded_blocks += file_client.headers_len();
        total_decoded_txns += file_client.total_transactions();

        let (mut pipeline, events) = build_pipeline(file_client, import_config.no_state)?;

        // override the tip
        pipeline.set_tip(tip.hash);
        debug!(target: "reth::import", ?tip, "Tip manually set");

        let latest_block_number =
            provider_factory.get_stage_checkpoint(StageId::Finish)?.map(|ch| ch.block_number);
        tokio::spawn(
            reth_node_events::node::handle_events(None, latest_block_number, events).boxed(),
        );

        // Run pipeline
        info!(target: "reth::import", "Starting sync pipeline");
        if import_config.fail_on_invalid_block {
            // Original behavior: fail on unwind
            tokio::select! {
                res = pipeline.run() => res?,
                _ = tokio::signal::ctrl_c() => {
                    info!(target: "reth::import", "Import interrupted by user");
                    break;
                },
            }
        } else {
            let result = tokio::select! {
                res = import_chunk(&provider_factory, &mut pipeline, tip.number, import_config.no_state, prepare_replay) => res?,
                _ = tokio::signal::ctrl_c() => {
                    info!(target: "reth::import", "Import interrupted by user");
                    break;
                },
            };

            match result {
                ControlFlow::Unwind { target, bad_block } => {
                    // An invalid block was encountered; stop at last valid block
                    let bad = bad_block.block.number;
                    warn!(
                        target: "reth::import",
                        bad_block = bad,
                        last_valid_block = target,
                        "Invalid block encountered during import; stopping at last valid block"
                    );
                    stopped_at = Some((bad, target));
                    break;
                }
                ControlFlow::Continue { block_number } => {
                    debug!(target: "reth::import", block_number, "Pipeline chunk completed");
                }
                ControlFlow::NoProgress { block_number } => {
                    debug!(target: "reth::import", ?block_number, "Pipeline made no progress");
                }
            }
        }

        sealed_header = provider_factory
            .sealed_header(provider_factory.last_block_number()?)?
            .expect("should have genesis");
    }

    let provider = provider_factory.provider()?;
    // Saturates because stopping on an invalid block can unwind below the starting header tip.
    let total_imported_blocks =
        provider.tx_ref().entries::<tables::HeaderNumbers>()?.saturating_sub(init_blocks);
    // A transaction counts as imported once the lookup stage has indexed its block. Saturates
    // because a lookup checkpoint behind the initial bodies means nothing new was indexed.
    let indexed_block =
        provider.get_stage_checkpoint(StageId::TransactionLookup)?.unwrap_or_default().block_number;
    let indexed_txns =
        provider.block_body_indices(indexed_block)?.map_or(0, |indices| indices.next_tx_num());
    let total_imported_txns = usize::try_from(indexed_txns.saturating_sub(init_txns))?;

    let (bad_block, last_valid_block) = stopped_at.unzip();
    let result = ImportResult {
        total_decoded_blocks,
        total_decoded_txns,
        total_imported_blocks,
        total_imported_txns,
        stopped_on_invalid_block: stopped_at.is_some(),
        bad_block,
        last_valid_block,
    };

    if result.stopped_on_invalid_block {
        info!(target: "reth::import",
            total_imported_blocks,
            total_imported_txns,
            bad_block = ?result.bad_block,
            last_valid_block = ?result.last_valid_block,
            "Import stopped at last valid block due to invalid block"
        );
    } else if !result.is_complete() {
        error!(target: "reth::import",
            total_decoded_blocks,
            total_imported_blocks,
            total_decoded_txns,
            total_imported_txns,
            "Chain was partially imported"
        );
    } else {
        info!(target: "reth::import",
            total_imported_blocks,
            total_imported_txns,
            "Chain was fully imported"
        );
    }

    Ok(result)
}

/// Runs a chunk and completes the valid prefix if a stage rejects a block.
async fn import_chunk<N: ProviderNodeTypes>(
    factory: &ProviderFactory<N>,
    pipeline: &mut Pipeline<N>,
    target: u64,
    no_state: bool,
    prepare_replay: impl FnOnce(&mut Pipeline<N>) -> Result<(), PipelineError>,
) -> eyre::Result<ControlFlow> {
    let block = match pipeline.run_to_block(target).await {
        Err(PipelineError::Stage(StageError::Block { block, .. })) => block,
        result => return Ok(result?),
    };
    let record = ImportRecovery {
        parent: BlockNumHash::new(block.block.number.saturating_sub(1), block.parent),
        rejected: Some(block.block.hash),
        no_state,
    };
    let bad_block =
        record.finish(factory, pipeline, prepare_replay).await?.map_or(block, |(bad, _)| bad);
    Ok(ControlFlow::Unwind { target: bad_block.block.number.saturating_sub(1), bad_block })
}

/// The candidate prefix and stage selection survive both the rewind and the forward replay.
#[derive(Serialize, Deserialize)]
struct ImportRecovery {
    parent: BlockNumHash,
    rejected: Option<B256>,
    no_state: bool,
}

impl ImportRecovery {
    async fn finish<N: ProviderNodeTypes>(
        &self,
        factory: &ProviderFactory<N>,
        pipeline: &mut Pipeline<N>,
        prepare_replay: impl FnOnce(&mut Pipeline<N>) -> Result<(), PipelineError>,
    ) -> eyre::Result<Option<(Box<BlockWithParent>, BlockErrorKind)>> {
        let provider = factory.database_provider_rw()?;
        provider.write_metadata(IMPORT_VALID_PREFIX, serde_json::to_vec(self)?)?;
        provider.commit()?;
        if !self.no_state {
            prepare_replay(pipeline)?;
        }
        pipeline.resume_unwind()?;

        let parent = self.parent.number;
        let mut earlier = None;
        // A different chain may have replaced the rejected block since the import stopped.
        if factory.block_hash(parent)? == Some(self.parent.hash) &&
            factory.block_hash(parent + 1)?.is_none_or(|hash| Some(hash) == self.rejected)
        {
            let mut base = parent;
            if !self.no_state {
                base = factory
                    .get_stage_checkpoint(StageId::MerkleExecute)?
                    .unwrap_or_default()
                    .block_number
                    .min(parent);
                let execution = factory
                    .get_stage_checkpoint(StageId::Execution)?
                    .unwrap_or_default()
                    .block_number;
                // A retried single-block pass can finish hashing its executed block in place.
                // Rewind a batch ahead of it without losing ancestors from earlier files.
                if execution > base.saturating_add(1).min(parent) {
                    pipeline.unwind_state_stages(base, parent.checked_add(1))?;
                }
            }
            for height in base..=parent {
                match pipeline.run_to_block(height).await {
                    Err(PipelineError::Stage(StageError::Block { block, error })) => {
                        earlier = Some((block, error));
                        break
                    }
                    Ok(ControlFlow::Unwind { .. }) => {
                        return Err(PipelineError::UnexpectedUnwind.into())
                    }
                    Ok(_) => {}
                    Err(error) => return Err(error.into()),
                }
            }
            let bad = earlier.as_ref().map_or(parent + 1, |(block, _)| block.block.number);
            pipeline.unwind(bad.saturating_sub(1), Some(bad))?;
        }
        let provider = factory.database_provider_rw()?;
        provider.delete_metadata(IMPORT_VALID_PREFIX)?;
        provider.commit()?;
        Ok(earlier)
    }
}

/// Builds import pipeline.
///
/// If configured to execute, all stages will run. Otherwise, only stages that don't require state
/// will run.
#[expect(clippy::too_many_arguments)]
pub fn build_import_pipeline_impl<N, C, E>(
    config: &Config,
    provider_factory: ProviderFactory<N>,
    consensus: &Arc<C>,
    file_client: Arc<FileClient<BlockTy<N>>>,
    static_file_producer: StaticFileProducer<ProviderFactory<N>>,
    disable_exec: bool,
    evm_config: E,
    runtime: reth_tasks::Runtime,
) -> eyre::Result<(Pipeline<N>, impl futures::Stream<Item = NodeEvent<N::Primitives>> + use<N, C, E>)>
where
    N: ProviderNodeTypes,
    C: FullConsensus<N::Primitives> + 'static,
    E: ConfigureEvm<Primitives = N::Primitives> + 'static,
{
    if !file_client.has_canonical_blocks() {
        eyre::bail!("unable to import non canonical blocks");
    }

    // The stages set their download ranges from the committed checkpoints when they run.
    let header_downloader = ReverseHeadersDownloaderBuilder::new(config.stages.headers)
        .build(file_client.clone(), consensus.clone())
        .into_task_with(&runtime);
    let body_downloader = BodiesDownloaderBuilder::new(config.stages.bodies)
        .build(file_client.clone(), consensus.clone(), provider_factory.clone())
        .into_task_with(&runtime);

    let (tip_tx, tip_rx) = watch::channel(B256::ZERO);

    let max_block = file_client.max_block().unwrap_or(0);

    let pipeline = Pipeline::builder()
        .with_tip_sender(tip_tx)
        // we want to sync all blocks the file client provides or 0 if empty
        .with_max_block(max_block)
        .with_fail_on_unwind(true)
        .add_stages(
            DefaultStages::new(
                provider_factory.clone(),
                tip_rx,
                consensus.clone(),
                header_downloader,
                body_downloader,
                evm_config,
                config.stages.clone(),
                PruneModes::default(),
                None,
            )
            .builder()
            .disable_all_if(&StageId::STATE_REQUIRED, || disable_exec),
        )
        .build(provider_factory, static_file_producer);

    let events = pipeline.events().map(Into::into);

    Ok((pipeline, events))
}
