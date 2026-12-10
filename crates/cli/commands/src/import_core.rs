//! Core import functionality without CLI dependencies.

use alloy_eips::eip1898::BlockWithParent;
use alloy_primitives::{BlockNumber, B256};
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
use reth_network_p2p::{
    bodies::downloader::BodyDownloader,
    headers::downloader::{HeaderDownloader, SyncTarget},
};
use reth_node_api::BlockTy;
use reth_node_events::node::NodeEvent;
use reth_provider::{
    providers::ProviderNodeTypes, BlockBodyIndicesProvider, BlockNumReader,
    DatabaseProviderFactory, HeaderProvider, ProviderError, ProviderFactory, StageCheckpointReader,
};
use reth_prune::PruneModes;
use reth_stages::{
    prelude::*, stages::ExecutionStage, ControlFlow, Pipeline, PipelineBuilder, PipelineError,
    StageId, StageSet,
};
use reth_static_file::StaticFileProducer;
use std::{path::Path, sync::Arc};
use tokio::sync::watch;
use tracing::{debug, error, info, warn};

/// Maximum number of block transitions kept in memory while checking intermediate roots.
const STATE_ROOT_BATCH_SIZE: BlockNumber = 128;

/// Configuration for importing blocks from RLP files.
#[derive(Debug, Clone, Default)]
pub struct ImportConfig {
    /// Disables stages that require state.
    pub no_state: bool,
    /// Chunk byte length to read from file.
    pub chunk_len: Option<u64>,
    /// If true, fail immediately when an invalid block is encountered.
    /// With state enabled, this checks every newly executed block's state root.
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

    let provider = provider_factory.provider()?;
    let init_blocks = provider.tx_ref().entries::<tables::HeaderNumbers>()?;
    // Read from the last stored body, because the header tip can be ahead of the bodies.
    let init_txns = provider
        .tx_ref()
        .cursor_read::<tables::BlockBodyIndices>()?
        .last()?
        .map_or(0, |(_, indices)| indices.next_tx_num());
    let execution = if import_config.no_state {
        ImportExecution::Disabled
    } else if import_config.fail_on_invalid_block &&
        config.prune.segments == PruneModes::default() &&
        *provider.prune_modes_ref() == PruneModes::default()
    {
        ImportExecution::CheckStateRoots
    } else {
        ImportExecution::Standard
    };
    drop(provider);

    let mut total_decoded_blocks = 0;
    let mut total_decoded_txns = 0;

    let mut sealed_header = provider_factory
        .sealed_header(provider_factory.last_block_number()?)?
        .expect("should have genesis");

    let static_file_producer =
        StaticFileProducer::new(provider_factory.clone(), config.prune.segments.clone());

    // Track if we stopped due to an invalid block
    let mut stopped_on_invalid_block = false;
    let mut bad_block_number: Option<u64> = None;
    let mut last_valid_block_number: Option<u64> = None;

    let skip_invalid_blocks = !import_config.fail_on_invalid_block;
    while let Some(file_client) = reader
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

        let mut pipeline = import_pipeline_builder(
            config,
            &provider_factory,
            &consensus,
            Arc::new(file_client),
            execution,
            executor.clone(),
            &runtime,
        )?
        .build(provider_factory.clone(), static_file_producer.clone());
        let events = pipeline.events().map(NodeEvent::<N::Primitives>::from);

        // override the tip
        pipeline.set_tip(tip.hash);
        debug!(target: "reth::import", ?tip, "Tip manually set");

        let latest_block_number =
            provider_factory.get_stage_checkpoint(StageId::Finish)?.map(|ch| ch.block_number);
        reth_concurrency::_async::spawn(
            reth_node_events::node::handle_events(None, latest_block_number, events).boxed(),
        );

        // Run pipeline
        info!(target: "reth::import", "Starting sync pipeline");
        if import_config.fail_on_invalid_block {
            reth_concurrency::_async::select! {
                res = run_strict_import(&mut pipeline, &provider_factory, tip.number, execution) => res?,
                _ = tokio::signal::ctrl_c() => {
                    info!(target: "reth::import", "Import interrupted by user");
                    break;
                },
            }
        } else {
            let result = reth_concurrency::_async::select! {
                res = import_chunk(&mut pipeline, sealed_header.num_hash().number) => res,
                _ = tokio::signal::ctrl_c() => {
                    info!(target: "reth::import", "Import interrupted by user");
                    break;
                },
            };

            match result {
                Ok(ControlFlow::Unwind { target, bad_block }) => {
                    // An invalid block was encountered; stop at last valid block
                    let bad = bad_block.block.number;
                    warn!(
                        target: "reth::import",
                        bad_block = bad,
                        last_valid_block = target,
                        "Invalid block encountered during import; stopping at last valid block"
                    );
                    stopped_on_invalid_block = true;
                    bad_block_number = Some(bad);
                    last_valid_block_number = Some(target);
                    break;
                }
                Ok(ControlFlow::Continue { block_number }) => {
                    debug!(target: "reth::import", block_number, "Pipeline chunk completed");
                }
                Ok(ControlFlow::NoProgress { block_number }) => {
                    debug!(target: "reth::import", ?block_number, "Pipeline made no progress");
                }
                Err(e) => {
                    // Propagate other pipeline errors
                    return Err(e.into());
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

    let result = ImportResult {
        total_decoded_blocks,
        total_decoded_txns,
        total_imported_blocks,
        total_imported_txns,
        stopped_on_invalid_block,
        bad_block: bad_block_number,
        last_valid_block: last_valid_block_number,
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

/// Reruns the buffered chunk below each rejected block while the bad block keeps moving down.
async fn import_chunk<N: ProviderNodeTypes>(
    pipeline: &mut Pipeline<N>,
    chunk_parent: BlockNumber,
) -> Result<ControlFlow, PipelineError> {
    let mut rejected = None::<Box<BlockWithParent>>;
    loop {
        match pipeline.run_loop().await? {
            ControlFlow::Unwind { target, bad_block }
                if (chunk_parent..bad_block.block.number).contains(&target) &&
                    rejected
                        .as_ref()
                        .is_none_or(|prev| bad_block.block.number < prev.block.number) =>
            {
                debug!(
                    target: "reth::import",
                    bad_block = bad_block.block.number,
                    unwind_target = target,
                    "Retrying chunk below rejected block"
                );
                // Even if Execution committed the parent, downstream stages may still be behind.
                pipeline.set_tip(bad_block.parent);
                rejected = Some(bad_block);
            }
            unwind @ ControlFlow::Unwind { .. } => return Ok(unwind),
            done => {
                // After replay, report the retained parent as the chunk's final height.
                return Ok(rejected.map_or(done, |bad_block| ControlFlow::Unwind {
                    target: bad_block.block.number - 1,
                    bad_block,
                }))
            }
        }
    }
}

/// Run strict import, verifying each newly executed root before downstream indexing.
async fn run_strict_import<N: ProviderNodeTypes>(
    pipeline: &mut Pipeline<N>,
    factory: &ProviderFactory<N>,
    tip: BlockNumber,
    execution: ImportExecution,
) -> Result<(), PipelineError> {
    if execution == ImportExecution::Disabled {
        return pipeline.run().await
    }
    if pipeline.run_until(StageId::SenderRecovery, None).await?.is_unwind() {
        return Err(PipelineError::UnexpectedUnwind)
    }

    let executed =
        factory.get_stage_checkpoint(StageId::Execution)?.unwrap_or_default().block_number;
    let mut verified =
        factory.get_stage_checkpoint(StageId::MerkleExecute)?.unwrap_or_default().block_number;
    if execution == ImportExecution::CheckStateRoots && executed == verified {
        while verified < tip {
            pipeline.set_max_block(verified.saturating_add(STATE_ROOT_BATCH_SIZE).min(tip));
            verified = pipeline
                .run_until(StageId::MerkleExecute, None)
                .await?
                .block_number()
                .ok_or(PipelineError::UnexpectedUnwind)?;
        }
    } else {
        // Merkle may lag execution on resume. Pruning on write also depends on the range.
        let first = if executed > verified { executed } else { executed.saturating_add(1) };
        for block in first..tip {
            pipeline.set_max_block(block);
            if pipeline.run_until(StageId::MerkleExecute, None).await?.is_unwind() {
                return Err(PipelineError::UnexpectedUnwind)
            }
        }
    }
    pipeline.set_max_block(tip);
    pipeline.run().await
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
    let execution =
        if disable_exec { ImportExecution::Disabled } else { ImportExecution::Standard };
    let pipeline = import_pipeline_builder(
        config,
        &provider_factory,
        consensus,
        file_client,
        execution,
        evm_config,
        &runtime,
    )?
    .build(provider_factory, static_file_producer);
    let events = pipeline.events().map(Into::into);
    Ok((pipeline, events))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportExecution {
    Disabled,
    Standard,
    CheckStateRoots,
}

fn import_pipeline_builder<N, C, E>(
    config: &Config,
    provider_factory: &ProviderFactory<N>,
    consensus: &Arc<C>,
    file_client: Arc<FileClient<BlockTy<N>>>,
    execution: ImportExecution,
    evm_config: E,
    runtime: &reth_tasks::Runtime,
) -> eyre::Result<PipelineBuilder<<ProviderFactory<N> as DatabaseProviderFactory>::ProviderRW>>
where
    N: ProviderNodeTypes,
    C: FullConsensus<N::Primitives> + 'static,
    E: ConfigureEvm<Primitives = N::Primitives> + 'static,
{
    if !file_client.has_canonical_blocks() {
        eyre::bail!("unable to import non canonical blocks");
    }

    // Retrieve latest header found in the database.
    let last_block_number = provider_factory.last_block_number()?;
    let local_head = provider_factory
        .sealed_header(last_block_number)?
        .ok_or_else(|| ProviderError::HeaderNotFound(last_block_number.into()))?;

    let mut header_downloader = ReverseHeadersDownloaderBuilder::new(config.stages.headers)
        .build(file_client.clone(), consensus.clone())
        .into_task_with(runtime);
    // TODO: The pipeline should correctly configure the downloader on its own.
    // Find the possibility to remove unnecessary pre-configuration.
    header_downloader.update_local_head(local_head);
    header_downloader.update_sync_target(SyncTarget::Tip(file_client.tip().unwrap()));

    let mut body_downloader = BodiesDownloaderBuilder::new(config.stages.bodies)
        .build(file_client.clone(), consensus.clone(), provider_factory.clone())
        .into_task_with(runtime);
    // TODO: The pipeline should correctly configure the downloader on its own.
    // Find the possibility to remove unnecessary pre-configuration.
    body_downloader
        .set_download_range(file_client.min_block().unwrap()..=file_client.max_block().unwrap())
        .expect("failed to set download range");

    let (tip_tx, tip_rx) = watch::channel(B256::ZERO);

    let max_block = file_client.max_block().unwrap_or(0);

    let checked_execution = (execution == ImportExecution::CheckStateRoots).then(|| {
        ExecutionStage::from_config(
            evm_config.clone(),
            consensus.clone(),
            config.stages.execution,
            config.stages.execution_external_clean_threshold(),
        )
        .with_state_root_checks()
    });
    let mut stages = DefaultStages::new(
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
    .builder();
    if let Some(stage) = checked_execution {
        stages = stages.set(stage);
    }
    let stages =
        stages.disable_all_if(&StageId::STATE_REQUIRED, || execution == ImportExecution::Disabled);
    Ok(Pipeline::<N>::builder()
        .with_tip_sender(tip_tx)
        // We want to sync all blocks the file client provides or 0 if empty.
        .with_max_block(max_block)
        .with_fail_on_unwind(true)
        .add_stages(stages))
}
