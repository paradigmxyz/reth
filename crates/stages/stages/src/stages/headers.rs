use alloy_consensus::BlockHeader;
use alloy_primitives::{BlockHash, BlockNumber, Bytes, B256};
use alloy_rlp::Decodable;
use futures_util::StreamExt;
use reth_concurrency::_async::time::{sleep, Sleep};
use reth_config::config::EtlConfig;
use reth_db_api::{
    cursor::{DbCursorRO, DbCursorRW},
    table::Value,
    tables,
    transaction::{DbTx, DbTxMut},
    DbTxUnwindExt, RawKey, RawTable, RawValue,
};
use reth_etl::Collector;
use reth_network_p2p::headers::{
    downloader::{HeaderDownloader, HeaderSyncGap, SyncTarget},
    error::HeadersDownloaderError,
};
use reth_primitives_traits::{FullBlockHeader, HeaderTy, NodePrimitives, SealedHeader};
use reth_provider::{
    providers::StaticFileWriter, BlockHashReader, DBProvider, HeaderSyncGapProvider,
    StaticFileProviderFactory,
};
use reth_stages_api::{
    CheckpointBlockRange, EntitiesCheckpoint, ExecInput, ExecOutput, HeadersCheckpoint, Stage,
    StageCheckpoint, StageError, StageId, UnwindInput, UnwindOutput,
};
use reth_static_file_types::StaticFileSegment;
use std::{
    pin::Pin,
    task::{ready, Context, Poll},
    time::Duration,
};

use tokio::sync::watch;
use tracing::*;

// How long the header download can go without delivering headers before the stage checks its
// progress. If it made none since the last check and the tip has moved, the stage moves the
// download to the latest tip, because peers may never serve the ancestry of a reorged out target.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// The longest the stall timeout grows to. It doubles with each move, so a target whose header is
// only slow to arrive still gets time to deliver it.
const MAX_STALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// The headers stage.
///
/// The headers stage downloads all block headers from the highest block in storage to
/// the perceived highest block on the network.
///
/// The headers are processed and data is inserted into static files, as well as into the
/// [`HeaderNumbers`][reth_db_api::tables::HeaderNumbers] table.
///
/// NOTE: This stage downloads headers in reverse and pushes them to the ETL [`Collector`]. It then
/// proceeds to push them sequentially to static files. The stage checkpoint is not updated until
/// this stage is done.
#[derive(Debug)]
pub struct HeaderStage<Provider, Downloader: HeaderDownloader> {
    /// Database handle.
    provider: Provider,
    /// Strategy for downloading the headers
    downloader: Downloader,
    /// The tip for the stage.
    ///
    /// This determines the sync target of the stage (set by the pipeline). A download in progress
    /// only moves to a new tip when it stalls.
    tip: watch::Receiver<B256>,
    /// Current sync gap.
    sync_gap: Option<HeaderSyncGap<Downloader::Header>>,
    /// ETL collector with `HeaderHash` -> `BlockNumber`
    hash_collector: Collector<BlockHash, BlockNumber>,
    /// ETL collector with `BlockNumber` -> `RLP-encoded SealedHeader`
    header_collector: Collector<BlockNumber, Bytes>,
    /// Returns true if the ETL collector has all necessary headers to fill the gap.
    is_etl_ready: bool,
    // Fires once the download has gone `stall_timeout` without delivering headers.
    stall_timer: Option<Pin<Box<Sleep>>>,
    // How long the download can go without delivering headers before the next stall check.
    stall_timeout: Duration,
    // The download's progress at the last stall check.
    last_progress: Option<BlockNumber>,
}

// === impl HeaderStage ===

impl<Provider, Downloader> HeaderStage<Provider, Downloader>
where
    Downloader: HeaderDownloader,
{
    /// Create a new header stage
    pub fn new(
        database: Provider,
        downloader: Downloader,
        tip: watch::Receiver<B256>,
        etl_config: EtlConfig,
    ) -> Self {
        Self {
            provider: database,
            downloader,
            tip,
            sync_gap: None,
            hash_collector: Collector::new(etl_config.file_size / 2, etl_config.dir.clone()),
            header_collector: Collector::new(etl_config.file_size / 2, etl_config.dir),
            is_etl_ready: false,
            stall_timer: None,
            stall_timeout: STALL_TIMEOUT,
            last_progress: None,
        }
    }

    /// Clear all ETL state. Called on error paths to prevent buffer pollution on retry.
    fn clear_etl_state(&mut self) {
        self.sync_gap = None;
        self.hash_collector.clear();
        self.header_collector.clear();
        self.is_etl_ready = false;
        self.reset_stall();
    }

    /// Resets the stall tracking once the download delivers headers or ends.
    fn reset_stall(&mut self) {
        self.stall_timer = None;
        self.stall_timeout = STALL_TIMEOUT;
    }

    /// Returns the target of the download in progress, or the latest tip if there is none.
    ///
    /// A download keeps its target because the tip can move with every new block, and restarting
    /// the download each time would never let a long one finish. The zero hash means that no tip
    /// has been set yet, so it is not kept.
    fn sync_target(&self) -> SyncTarget {
        match &self.sync_gap {
            Some(gap) if gap.target != SyncTarget::Tip(B256::ZERO) => gap.target.clone(),
            _ => SyncTarget::Tip(*self.tip.borrow()),
        }
    }

    // Polls the stall timer of a pending download. When it fires and the download made no progress
    // since the last check, warns, and moves the download to the latest tip if the tip moved.
    fn poll_stall(&mut self, cx: &mut Context<'_>) -> Poll<()>
    where
        Downloader::Header: BlockHeader + Clone,
    {
        let timeout = self.stall_timeout;
        let timer = self.stall_timer.get_or_insert_with(|| Box::pin(sleep(timeout)));
        ready!(timer.as_mut().poll(cx));
        self.stall_timer = None;

        let Some(gap) = &self.sync_gap else { return Poll::Ready(()) };
        // A download whose lowest validated block keeps falling makes progress, and moving it would
        // lose that.
        let progress = self.downloader.sync_progress();
        let last = std::mem::replace(&mut self.last_progress, progress);
        if progress.is_some_and(|now| last.is_none_or(|last| now < last)) {
            self.stall_timeout = STALL_TIMEOUT;
            return Poll::Ready(())
        }

        let target = gap.target.tip();
        let head = gap.local_head.number();
        let latest = *self.tip.borrow();
        let collected = self.header_collector.len();
        // Peers served the chain of collected headers, so moving would only throw them away.
        if collected > 0 || gap.target == SyncTarget::Tip(latest) {
            warn!(target: "sync::stages::headers", ?target, head, ?progress, collected, ?timeout, "Header download stalled");
            return Poll::Ready(())
        }

        // The downloader switches in the same step, so a tip that moves back cannot resume it.
        warn!(target: "sync::stages::headers", ?target, %latest, head, ?timeout, "Header download stalled, moving it to the latest tip");
        let gap =
            HeaderSyncGap { local_head: gap.local_head.clone(), target: SyncTarget::Tip(latest) };
        self.set_sync_gap(gap);
        self.stall_timeout = (timeout * 2).min(MAX_STALL_TIMEOUT);
        Poll::Ready(())
    }

    // Points the download at `gap`, and starts its stall tracking over.
    fn set_sync_gap(&mut self, gap: HeaderSyncGap<Downloader::Header>)
    where
        Downloader::Header: Clone,
    {
        self.downloader.update_sync_gap(gap.local_head.clone(), gap.target.clone());
        self.sync_gap = Some(gap);
        self.stall_timer = None;
        self.last_progress = None;
    }

    /// Write downloaded headers to storage from ETL.
    ///
    /// Writes to static files ( `Header | HeaderTD | HeaderHash` ) and [`tables::HeaderNumbers`]
    /// database table.
    fn write_headers<P>(&mut self, provider: &P) -> Result<BlockNumber, StageError>
    where
        P: DBProvider<Tx: DbTxMut> + StaticFileProviderFactory,
        Downloader: HeaderDownloader<Header = <P::Primitives as NodePrimitives>::BlockHeader>,
        <P::Primitives as NodePrimitives>::BlockHeader: Value + FullBlockHeader,
    {
        let total_headers = self.header_collector.len();

        info!(target: "sync::stages::headers", total = total_headers, "Writing headers");

        let static_file_provider = provider.static_file_provider();

        // Consistency check of expected headers in static files vs DB is done on provider::sync_gap
        // when poll_execute_ready is polled.
        let mut last_header_number = static_file_provider
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .unwrap_or_default();

        // Although headers were downloaded in reverse order, the collector iterates it in ascending
        // order
        let mut writer = static_file_provider.latest_writer(StaticFileSegment::Headers)?;
        let interval = (total_headers / 10).max(1);
        for (index, header) in self.header_collector.iter()?.enumerate() {
            let (_, header_buf) = header?;

            if index > 0 && index.is_multiple_of(interval) && total_headers > 100 {
                info!(target: "sync::stages::headers", progress = %format_args!("{:.2}%", (index as f64 / total_headers as f64) * 100.0), "Writing headers");
            }

            let sealed_header: SealedHeader<Downloader::Header> = SealedHeader::new_unhashed(
                Decodable::decode(&mut header_buf.as_slice())
                    .map_err(|err| StageError::Fatal(Box::new(err)))?,
            );

            let (header, header_hash) = sealed_header.split_ref();
            if header.number() == 0 {
                continue
            }
            last_header_number = header.number();

            // Append to Headers segment
            writer.append_header(header, header_hash)?;
        }

        info!(target: "sync::stages::headers", total = total_headers, "Writing headers hash index");

        let mut cursor_header_numbers =
            provider.tx_ref().cursor_write::<RawTable<tables::HeaderNumbers>>()?;
        // If we only have the genesis block hash, then we are at first sync, and we can remove it,
        // add it to the collector and use tx.append on all hashes.
        let first_sync = if provider.tx_ref().entries::<RawTable<tables::HeaderNumbers>>()? == 1 &&
            let Some((hash, block_number)) = cursor_header_numbers.last()? &&
            block_number.value()? == 0
        {
            self.hash_collector.insert(hash.key()?, 0)?;
            cursor_header_numbers.delete_current()?;
            true
        } else {
            false
        };

        // Since ETL sorts all entries by hashes, we are either appending (first sync) or inserting
        // in order (further syncs).
        for (index, hash_to_number) in self.hash_collector.iter()?.enumerate() {
            let (hash, number) = hash_to_number?;

            if index > 0 && index.is_multiple_of(interval) && total_headers > 100 {
                info!(target: "sync::stages::headers", progress = %format_args!("{:.2}%", (index as f64 / total_headers as f64) * 100.0), "Writing headers hash index");
            }

            if first_sync {
                cursor_header_numbers.append(
                    RawKey::<BlockHash>::from_vec(hash),
                    &RawValue::<BlockNumber>::from_vec(number),
                )?;
            } else {
                cursor_header_numbers.upsert(
                    RawKey::<BlockHash>::from_vec(hash),
                    &RawValue::<BlockNumber>::from_vec(number),
                )?;
            }
        }

        Ok(last_header_number)
    }
}

impl<Provider, P, D> Stage<Provider> for HeaderStage<P, D>
where
    Provider: DBProvider<Tx: DbTxMut> + StaticFileProviderFactory,
    P: HeaderSyncGapProvider<Header = <Provider::Primitives as NodePrimitives>::BlockHeader>,
    D: HeaderDownloader<Header = <Provider::Primitives as NodePrimitives>::BlockHeader>,
    <Provider::Primitives as NodePrimitives>::BlockHeader: FullBlockHeader + Value,
{
    /// Return the id of the stage
    fn id(&self) -> StageId {
        StageId::Headers
    }

    fn poll_execute_ready(
        &mut self,
        cx: &mut Context<'_>,
        input: ExecInput,
    ) -> Poll<Result<(), StageError>> {
        let current_checkpoint = input.checkpoint();

        // Return if stage has already completed the gap on the ETL files
        if self.is_etl_ready {
            return Poll::Ready(Ok(()))
        }

        // Lookup the head and tip of the sync range
        let local_head = self.provider.local_tip_header(current_checkpoint.block_number)?;
        let target = self.sync_target();
        let gap = HeaderSyncGap { local_head, target };
        let tip = gap.target.tip();

        // Nothing to sync
        if gap.is_closed() {
            info!(
                target: "sync::stages::headers",
                checkpoint = %current_checkpoint.block_number,
                target = ?tip,
                "Target block already reached"
            );
            self.is_etl_ready = true;
            self.sync_gap = Some(gap);
            return Poll::Ready(Ok(()))
        }

        debug!(target: "sync::stages::headers", ?tip, head = ?gap.local_head.hash(), "Commencing sync");
        let local_head_number = gap.local_head.number();

        // let the downloader know what to sync
        if self.sync_gap != Some(gap.clone()) {
            self.set_sync_gap(gap);
        }

        // We only want to stop once we have all the headers on ETL filespace (disk).
        loop {
            let Poll::Ready(next) = self.downloader.poll_next_unpin(cx) else {
                ready!(self.poll_stall(cx));
                // Poll again, to move to the latest tip or to start the next stall timer.
                cx.waker().wake_by_ref();
                return Poll::Pending
            };
            match next {
                Some(Ok(headers)) => {
                    self.reset_stall();
                    info!(target: "sync::stages::headers", total = headers.len(), from_block = headers.first().map(|h| h.number()), to_block = headers.last().map(|h| h.number()), "Received headers");
                    for header in headers {
                        let header_number = header.number();
                        // A target at or below the local head leaves nothing to download, and
                        // collecting it would keep the download from moving on.
                        if header_number <= local_head_number {
                            continue
                        }

                        self.hash_collector.insert(header.hash(), header_number)?;
                        self.header_collector
                            .insert(header_number, Bytes::from(alloy_rlp::encode(&*header)))?;

                        // Headers are downloaded in reverse, so if we reach here, we know we have
                        // filled the gap.
                        if header_number == local_head_number + 1 {
                            self.is_etl_ready = true;
                            return Poll::Ready(Ok(()))
                        }
                    }
                }
                Some(Err(HeadersDownloaderError::DetachedHead { local_head, header, error })) => {
                    error!(target: "sync::stages::headers", %error, "Cannot attach header to head");
                    self.clear_etl_state();
                    return Poll::Ready(Err(StageError::DetachedHead {
                        local_head: Box::new(local_head.block_with_parent()),
                        header: Box::new(header.block_with_parent()),
                        error,
                    }))
                }
                None => {
                    self.clear_etl_state();
                    return Poll::Ready(Err(StageError::ChannelClosed))
                }
            }
        }
    }

    /// Download the headers in reverse order (falling block numbers)
    /// starting from the tip of the chain
    fn execute(&mut self, provider: &Provider, input: ExecInput) -> Result<ExecOutput, StageError> {
        let current_checkpoint = input.checkpoint();
        // The next download starts without the backoff of this one.
        self.reset_stall();

        if self.sync_gap.take().ok_or(StageError::MissingSyncGap)?.is_closed() {
            self.is_etl_ready = false;
            return Ok(ExecOutput::done(current_checkpoint))
        }

        // We should be here only after we have downloaded all headers into the disk buffer (ETL).
        if !self.is_etl_ready {
            return Err(StageError::MissingDownloadBuffer)
        }

        // Reset flag
        self.is_etl_ready = false;

        // Write the headers and related tables to DB from ETL space
        let to_be_processed = self.hash_collector.len() as u64;
        let last_header_number = self.write_headers(provider)?;

        // Clear ETL collectors
        self.hash_collector.clear();
        self.header_collector.clear();

        // We only reach here if all headers have been downloaded by ETL, and pushed to DB all
        // in one stage run.
        Ok(ExecOutput::done(
            StageCheckpoint::new(last_header_number).with_headers_stage_checkpoint(
                HeadersCheckpoint {
                    block_range: CheckpointBlockRange {
                        from: input.checkpoint().block_number,
                        to: last_header_number,
                    },
                    progress: EntitiesCheckpoint {
                        processed: input.checkpoint().block_number + to_be_processed,
                        total: last_header_number,
                    },
                },
            ),
        ))
    }

    /// Unwind the stage.
    fn unwind(
        &mut self,
        provider: &Provider,
        input: UnwindInput,
    ) -> Result<UnwindOutput, StageError> {
        self.clear_etl_state();

        // First unwind the db tables, until the unwind_to block number. use the walker to unwind
        // HeaderNumbers based on the index in CanonicalHeaders
        // unwind from the next block number since the unwind_to block is exclusive
        provider
            .tx_ref()
            .unwind_table_by_walker::<tables::CanonicalHeaders, tables::HeaderNumbers>(
                (input.unwind_to + 1)..,
            )?;
        provider.tx_ref().unwind_table_by_num::<tables::CanonicalHeaders>(input.unwind_to)?;
        let unfinalized_headers_unwound = provider.tx_ref().unwind_table_by_num::<tables::Headers<
            HeaderTy<Provider::Primitives>,
        >>(input.unwind_to)?;

        // determine how many headers to unwind from the static files based on the highest block and
        // the unwind_to block
        let static_file_provider = provider.static_file_provider();
        let highest_block = static_file_provider
            .get_highest_static_file_block(StaticFileSegment::Headers)
            .unwrap_or_default();
        let static_file_headers_to_unwind = highest_block - input.unwind_to;
        for block_number in (input.unwind_to + 1)..=highest_block {
            let hash = static_file_provider.block_hash(block_number)?;
            // we have to delete from HeaderNumbers here as well as in the above unwind, since that
            // mapping contains entries for both headers in the db and headers in static files
            //
            // so if we are unwinding past the lowest block in the db, we have to iterate through
            // the HeaderNumbers entries that we'll delete in static files below
            if let Some(header_hash) = hash {
                provider.tx_ref().delete::<tables::HeaderNumbers>(header_hash, None)?;
            }
        }

        // Now unwind the static files until the unwind_to block number
        let mut writer = static_file_provider.latest_writer(StaticFileSegment::Headers)?;
        writer.prune_headers(static_file_headers_to_unwind)?;

        // Set the stage checkpoint entities processed based on how much we unwound - we add the
        // headers unwound from static files and db
        let stage_checkpoint =
            input.checkpoint.headers_stage_checkpoint().map(|stage_checkpoint| HeadersCheckpoint {
                block_range: stage_checkpoint.block_range,
                progress: EntitiesCheckpoint {
                    processed: stage_checkpoint.progress.processed.saturating_sub(
                        static_file_headers_to_unwind + unfinalized_headers_unwound as u64,
                    ),
                    total: stage_checkpoint.progress.total,
                },
            });

        let mut checkpoint = StageCheckpoint::new(input.unwind_to);
        if let Some(stage_checkpoint) = stage_checkpoint {
            checkpoint = checkpoint.with_headers_stage_checkpoint(stage_checkpoint);
        }

        Ok(UnwindOutput { checkpoint })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{
        stage_test_suite, ExecuteStageTestRunner, StageTestRunner, UnwindStageTestRunner,
    };
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use assert_matches::assert_matches;
    use futures_util::Stream;
    use reth_concurrency::_async::time::timeout;
    use reth_network_p2p::{
        headers::error::HeadersDownloaderResult, test_utils::TestHeaderDownloader,
    };
    use reth_provider::{
        test_utils::{insert_headers, MockNodeTypesWithDB},
        DatabaseProviderFactory, ProviderFactory, StaticFileProviderFactory,
    };
    use reth_stages_api::StageUnitCheckpoint;
    use reth_testing_utils::generators::{self, random_header, random_header_range};
    use std::{
        collections::{HashMap, VecDeque},
        future::poll_fn,
        pin::Pin,
        sync::Arc,
        task::Waker,
        time::Duration,
    };
    use test_runner::HeadersTestRunner;

    mod test_runner {
        use super::*;
        use crate::test_utils::{TestRunnerError, TestStageDB};
        use reth_consensus::test_utils::TestConsensus;
        use reth_downloaders::headers::reverse_headers::{
            ReverseHeadersDownloader, ReverseHeadersDownloaderBuilder,
        };
        use reth_network_p2p::test_utils::{TestHeaderDownloader, TestHeadersClient};
        use reth_provider::{test_utils::MockNodeTypesWithDB, BlockNumReader, HeaderProvider};
        use tokio::sync::watch;

        pub(crate) struct HeadersTestRunner<D: HeaderDownloader> {
            pub(crate) client: TestHeadersClient,
            channel: (watch::Sender<B256>, watch::Receiver<B256>),
            downloader_factory: Box<dyn Fn() -> D + Send + Sync + 'static>,
            db: TestStageDB,
        }

        impl Default for HeadersTestRunner<TestHeaderDownloader> {
            fn default() -> Self {
                let client = TestHeadersClient::default();
                Self {
                    client: client.clone(),
                    channel: watch::channel(B256::ZERO),

                    downloader_factory: Box::new(move || {
                        TestHeaderDownloader::new(client.clone(), 1000, 1000)
                    }),
                    db: TestStageDB::default(),
                }
            }
        }

        impl<D: HeaderDownloader<Header = alloy_consensus::Header> + 'static> StageTestRunner
            for HeadersTestRunner<D>
        {
            type S = HeaderStage<ProviderFactory<MockNodeTypesWithDB>, D>;

            fn db(&self) -> &TestStageDB {
                &self.db
            }

            fn stage(&self) -> Self::S {
                HeaderStage::new(
                    self.db.factory.clone(),
                    (*self.downloader_factory)(),
                    self.channel.1.clone(),
                    EtlConfig::default(),
                )
            }
        }

        impl<D: HeaderDownloader<Header = alloy_consensus::Header> + 'static> ExecuteStageTestRunner
            for HeadersTestRunner<D>
        {
            type Seed = Vec<SealedHeader>;

            fn seed_execution(&mut self, input: ExecInput) -> Result<Self::Seed, TestRunnerError> {
                let mut rng = generators::rng();
                let start = input.checkpoint().block_number;
                let headers = random_header_range(&mut rng, 0..start + 1, B256::ZERO);
                let head = headers.last().cloned().unwrap();
                self.db.insert_headers(headers.iter())?;

                // use previous checkpoint as seed size
                let end = input.target.unwrap_or_default() + 1;

                if start + 1 >= end {
                    return Ok(Vec::default())
                }

                let mut headers = random_header_range(&mut rng, start + 1..end, head.hash());
                headers.insert(0, head);
                Ok(headers)
            }

            /// Validate stored headers
            fn validate_execution(
                &self,
                input: ExecInput,
                output: Option<ExecOutput>,
            ) -> Result<(), TestRunnerError> {
                let initial_checkpoint = input.checkpoint().block_number;
                match output {
                    Some(output) if output.checkpoint.block_number > initial_checkpoint => {
                        let provider = self.db.factory.provider()?;

                        for block_num in initial_checkpoint..output.checkpoint.block_number {
                            // look up the header hash
                            let hash = provider.block_hash(block_num)?.expect("no header hash");

                            // validate the header number
                            assert_eq!(provider.block_number(hash)?, Some(block_num));

                            // validate the header
                            let header = provider.header_by_number(block_num)?;
                            assert!(header.is_some());
                            let header = SealedHeader::seal_slow(header.unwrap());
                            assert_eq!(header.hash(), hash);
                        }
                    }
                    _ => self.check_no_header_entry_above(initial_checkpoint)?,
                };
                Ok(())
            }

            async fn after_execution(&self, headers: Self::Seed) -> Result<(), TestRunnerError> {
                self.client.extend(headers.iter().map(|h| h.clone_header())).await;
                let tip = if headers.is_empty() {
                    let tip = random_header(&mut generators::rng(), 0, None);
                    self.db.insert_headers(std::iter::once(&tip))?;
                    tip.hash()
                } else {
                    headers.last().unwrap().hash()
                };
                self.send_tip(tip);
                Ok(())
            }
        }

        impl<D: HeaderDownloader<Header = alloy_consensus::Header> + 'static> UnwindStageTestRunner
            for HeadersTestRunner<D>
        {
            fn validate_unwind(&self, input: UnwindInput) -> Result<(), TestRunnerError> {
                self.check_no_header_entry_above(input.unwind_to)
            }
        }

        impl HeadersTestRunner<ReverseHeadersDownloader<TestHeadersClient>> {
            pub(crate) fn with_linear_downloader() -> Self {
                let client = TestHeadersClient::default();
                Self {
                    client: client.clone(),
                    channel: watch::channel(B256::ZERO),
                    downloader_factory: Box::new(move || {
                        ReverseHeadersDownloaderBuilder::default()
                            .stream_batch_size(500)
                            .build(client.clone(), Arc::new(TestConsensus::default()))
                    }),
                    db: TestStageDB::default(),
                }
            }
        }

        impl<D: HeaderDownloader> HeadersTestRunner<D> {
            pub(crate) fn check_no_header_entry_above(
                &self,
                block: BlockNumber,
            ) -> Result<(), TestRunnerError> {
                self.db
                    .ensure_no_entry_above_by_value::<tables::HeaderNumbers, _>(block, |val| val)?;
                self.db.ensure_no_entry_above::<tables::CanonicalHeaders, _>(block, |key| key)?;
                self.db.ensure_no_entry_above::<tables::Headers, _>(block, |key| key)?;
                Ok(())
            }

            pub(crate) fn send_tip(&self, tip: B256) {
                self.channel.0.send(tip).expect("failed to send tip");
            }
        }
    }

    stage_test_suite!(HeadersTestRunner, headers);

    /// Execute the stage with linear downloader, unwinds, and ensures that the database tables
    /// along with the static files are cleaned up.
    #[reth_concurrency::test]
    async fn execute_with_linear_downloader_unwind() {
        let mut runner = HeadersTestRunner::with_linear_downloader();
        let (checkpoint, previous_stage) = (1000, 1200);
        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(checkpoint)),
        };
        let headers = runner.seed_execution(input).expect("failed to seed execution");
        let rx = runner.execute(input);

        runner.client.extend(headers.iter().rev().map(|h| h.clone_header())).await;

        // skip `after_execution` hook for linear downloader
        let tip = headers.last().unwrap();
        runner.send_tip(tip.hash());

        let result = rx.await.unwrap();
        runner.db().factory.static_file_provider().commit().unwrap();
        assert_matches!(result, Ok(ExecOutput { checkpoint: StageCheckpoint {
            block_number,
            stage_checkpoint: Some(StageUnitCheckpoint::Headers(HeadersCheckpoint {
                block_range: CheckpointBlockRange {
                    from,
                    to
                },
                progress: EntitiesCheckpoint {
                    processed,
                    total,
                }
            }))
        }, done: true }) if block_number == tip.number &&
            from == checkpoint && to == previous_stage &&
            // -1 because we don't need to download the local head
            processed == checkpoint + headers.len() as u64 - 1 && total == tip.number
        );
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "validation failed");
        assert!(runner.stage().hash_collector.is_empty());
        assert!(runner.stage().header_collector.is_empty());

        // let's insert some blocks using append_blocks_with_state
        let sealed_headers = random_header_range(
            &mut generators::rng(),
            tip.number + 1..tip.number + 10,
            tip.hash(),
        );

        insert_headers(&runner.db().factory, &sealed_headers);

        // now we can unwind 10 blocks
        let unwind_input = UnwindInput {
            checkpoint: StageCheckpoint::new(tip.number + 10),
            unwind_to: tip.number,
            bad_block: None,
        };

        let unwind_output = runner.unwind(unwind_input).await.unwrap();
        assert_eq!(unwind_output.checkpoint.block_number, tip.number);

        // validate the unwind, ensure that the tables are cleaned up
        assert!(runner.validate_unwind(unwind_input).is_ok());
    }

    /// Execute the stage with linear downloader
    #[reth_concurrency::test]
    async fn execute_with_linear_downloader() {
        let mut runner = HeadersTestRunner::with_linear_downloader();
        let (checkpoint, previous_stage) = (1000, 1200);
        let input = ExecInput {
            target: Some(previous_stage),
            checkpoint: Some(StageCheckpoint::new(checkpoint)),
        };
        let headers = runner.seed_execution(input).expect("failed to seed execution");
        let rx = runner.execute(input);

        runner.client.extend(headers.iter().rev().map(|h| h.clone_header())).await;

        // skip `after_execution` hook for linear downloader
        let tip = headers.last().unwrap();
        runner.send_tip(tip.hash());

        let result = rx.await.unwrap();
        runner.db().factory.static_file_provider().commit().unwrap();
        assert_matches!(result, Ok(ExecOutput { checkpoint: StageCheckpoint {
            block_number,
            stage_checkpoint: Some(StageUnitCheckpoint::Headers(HeadersCheckpoint {
                block_range: CheckpointBlockRange {
                    from,
                    to
                },
                progress: EntitiesCheckpoint {
                    processed,
                    total,
                }
            }))
        }, done: true }) if block_number == tip.number &&
            from == checkpoint && to == previous_stage &&
            // -1 because we don't need to download the local head
            processed == checkpoint + headers.len() as u64 - 1 && total == tip.number
        );
        assert!(runner.validate_execution(input, result.ok()).is_ok(), "validation failed");
        assert!(runner.stage().hash_collector.is_empty());
        assert!(runner.stage().header_collector.is_empty());
    }

    type TestProviderRW =
        <ProviderFactory<MockNodeTypesWithDB> as DatabaseProviderFactory>::ProviderRW;

    // Serves scripted header batches for each sync target, one batch per poll. A target without a
    // script is like one no peer has: it gets no target header and no batches.
    #[derive(Debug, Default)]
    struct ScriptedDownloader {
        /// Batches to serve for each target, highest headers first.
        scripts: HashMap<B256, VecDeque<Vec<SealedHeader>>>,
        /// Batches left for the current target.
        batches: VecDeque<Vec<SealedHeader>>,
        /// Every target the stage set, in order.
        targets: Vec<B256>,
        // The lowest header served for the current target, unless a test sets it.
        progress: Option<BlockNumber>,
        /// Set after a batch, so the stage has to poll again for the next one.
        yielded: bool,
    }

    impl HeaderDownloader for ScriptedDownloader {
        type Header = Header;

        fn update_local_head(&mut self, _head: SealedHeader) {}

        fn update_sync_target(&mut self, target: SyncTarget) {
            let SyncTarget::Tip(tip) = target else { panic!("the stage syncs to a tip") };
            self.targets.push(tip);
            self.batches = self.scripts.get(&tip).cloned().unwrap_or_default();
            self.progress = None;
        }

        fn set_batch_size(&mut self, _limit: usize) {}

        fn sync_progress(&self) -> Option<BlockNumber> {
            self.progress
        }
    }

    impl Stream for ScriptedDownloader {
        type Item = HeadersDownloaderResult<Vec<SealedHeader>, Header>;

        fn poll_next(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            if std::mem::take(&mut this.yielded) {
                return Poll::Pending
            }
            let Some(batch) = this.batches.pop_front() else { return Poll::Pending };
            this.progress = batch.last().map(|header| header.number);
            this.yielded = true;
            Poll::Ready(Some(Ok(batch)))
        }
    }

    /// Seeds the database with headers up to block 100 and returns it with the headers from
    /// block 120 down to block 101, which the stage has to download.
    fn seed_scripted_gap() -> (HeadersTestRunner<TestHeaderDownloader>, ExecInput, Vec<SealedHeader>)
    {
        let mut runner = HeadersTestRunner::default();
        let input = ExecInput { target: Some(120), checkpoint: Some(StageCheckpoint::new(100)) };
        let headers = runner.seed_execution(input).expect("failed to seed execution");
        let gap = headers[1..].iter().rev().cloned().collect();
        (runner, input, gap)
    }

    fn scripted_stage(
        runner: &HeadersTestRunner<TestHeaderDownloader>,
        scripts: HashMap<B256, VecDeque<Vec<SealedHeader>>>,
        tip: watch::Receiver<B256>,
    ) -> HeaderStage<ProviderFactory<MockNodeTypesWithDB>, ScriptedDownloader> {
        let downloader = ScriptedDownloader { scripts, ..Default::default() };
        HeaderStage::new(runner.db().factory.clone(), downloader, tip, EtlConfig::default())
    }

    /// Polls the stage for `secs` seconds and asserts that it is still waiting on its download.
    async fn wait_pending(
        stage: &mut HeaderStage<ProviderFactory<MockNodeTypesWithDB>, ScriptedDownloader>,
        input: ExecInput,
        secs: u64,
    ) {
        let ready =
            timeout(Duration::from_secs(secs), poll_fn(|cx| poll_ready(stage, cx, input))).await;
        assert!(ready.is_err(), "the download must still be waiting");
    }

    fn poll_ready(
        stage: &mut HeaderStage<ProviderFactory<MockNodeTypesWithDB>, ScriptedDownloader>,
        cx: &mut Context<'_>,
        input: ExecInput,
    ) -> Poll<Result<(), StageError>> {
        Stage::<TestProviderRW>::poll_execute_ready(stage, cx, input)
    }

    // A stalled download that collected headers keeps its target, since peers served its chain.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stalled_download_keeps_a_target_it_has_headers_for() {
        let (runner, input, mut gap) = seed_scripted_gap();
        let target = gap[0].hash();
        let unserved = B256::random();
        let lower = gap.split_off(10);
        let scripts = HashMap::from([(target, VecDeque::from([gap]))]);
        let (tip_tx, tip_rx) = watch::channel(unserved);
        let mut stage = scripted_stage(&runner, scripts, tip_rx);
        wait_pending(&mut stage, input, 1).await;
        tip_tx.send_replace(target);
        wait_pending(&mut stage, input, 30).await;
        assert_eq!(stage.downloader.targets, vec![unserved, target]);

        tip_tx.send_replace(unserved);
        wait_pending(&mut stage, input, 600).await;
        assert_eq!(stage.downloader.targets, vec![unserved, target]);
        assert_eq!(stage.header_collector.len(), 10);

        stage.downloader.batches.push_back(lower);
        let ready =
            timeout(Duration::from_secs(1), poll_fn(|cx| poll_ready(&mut stage, cx, input))).await;
        assert_matches!(ready, Ok(Ok(())));
        assert_eq!(stage.header_collector.len(), 20);
    }

    /// A target at or below the local head leaves nothing to collect, so a stall can still move
    /// the download to the latest tip.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stalled_download_moves_past_a_target_below_the_head() {
        let (runner, input, gap) = seed_scripted_gap();
        let target = gap[0].hash();
        let below = random_header(&mut generators::rng(), 95, None);
        let scripts = HashMap::from([
            (below.hash(), VecDeque::from([vec![below.clone()]])),
            (target, VecDeque::from([gap])),
        ]);
        let (tip_tx, tip_rx) = watch::channel(below.hash());
        let mut stage = scripted_stage(&runner, scripts, tip_rx);
        wait_pending(&mut stage, input, 1).await;
        tip_tx.send_replace(target);

        let ready =
            timeout(Duration::from_secs(600), poll_fn(|cx| poll_ready(&mut stage, cx, input)))
                .await;
        assert_matches!(ready, Ok(Ok(())));
        assert_eq!(stage.downloader.targets, vec![below.hash(), target]);
    }

    // A download whose target header never arrives moves at the first check after the tip moved.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stalled_download_moves_off_an_unserved_target() {
        let (runner, input, gap) = seed_scripted_gap();
        let target = gap[0].hash();
        let unserved = B256::random();
        let scripts = HashMap::from([(target, VecDeque::from([gap]))]);
        let (tip_tx, tip_rx) = watch::channel(unserved);
        let mut stage = scripted_stage(&runner, scripts, tip_rx);
        wait_pending(&mut stage, input, 31).await;
        assert_eq!(stage.downloader.targets, vec![unserved]);
        tip_tx.send_replace(target);

        let ready =
            timeout(Duration::from_secs(30), poll_fn(|cx| poll_ready(&mut stage, cx, input))).await;
        assert_matches!(ready, Ok(Ok(())));
        assert_eq!(stage.downloader.targets, vec![unserved, target]);
    }

    // A download whose ancestry stops advancing moves to the latest tip. The move sticks if the tip
    // moves back, and the new target's progress is not measured against the old one's.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stalled_download_moves_once_its_progress_stops() {
        let (runner, input, gap) = seed_scripted_gap();
        let target = gap[0].hash();
        let reorged = B256::random();
        let (tip_tx, tip_rx) = watch::channel(reorged);
        let mut stage = scripted_stage(&runner, HashMap::default(), tip_rx);
        wait_pending(&mut stage, input, 1).await;
        stage.downloader.progress = Some(110);
        wait_pending(&mut stage, input, 30).await;
        tip_tx.send_replace(target);
        wait_pending(&mut stage, input, 30).await;
        assert_eq!(stage.downloader.targets, vec![reorged, target]);

        tip_tx.send_replace(reorged);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(poll_ready(&mut stage, &mut cx, input).is_pending());
        assert_eq!(stage.downloader.targets, vec![reorged, target]);

        stage.downloader.progress = Some(120);
        tip_tx.send_replace(B256::random());
        wait_pending(&mut stage, input, 60).await;
        stage.downloader.batches.push_back(gap);
        let ready =
            timeout(Duration::from_secs(1), poll_fn(|cx| poll_ready(&mut stage, cx, input))).await;
        assert_matches!(ready, Ok(Ok(())));
        assert_eq!(stage.downloader.targets, vec![reorged, target]);
    }

    // A download keeps its target while its validated ancestry advances, even without a batch,
    // since it is slow rather than stuck.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stalled_download_keeps_a_target_while_it_progresses() {
        let (runner, input, gap) = seed_scripted_gap();
        let target = gap[0].hash();
        let scripts = HashMap::from([(target, VecDeque::new())]);
        let (tip_tx, tip_rx) = watch::channel(target);
        let mut stage = scripted_stage(&runner, scripts, tip_rx);
        wait_pending(&mut stage, input, 1).await;
        tip_tx.send_replace(B256::random());

        // The target header arrives before the first check, an ancestor before the second.
        stage.downloader.progress = Some(120);
        wait_pending(&mut stage, input, 30).await;
        stage.downloader.progress = Some(110);
        wait_pending(&mut stage, input, 30).await;
        assert_eq!(stage.downloader.targets, vec![target]);

        stage.downloader.batches.push_back(gap);
        let ready =
            timeout(Duration::from_secs(1), poll_fn(|cx| poll_ready(&mut stage, cx, input))).await;
        assert_matches!(ready, Ok(Ok(())));
        assert_eq!(stage.downloader.targets, vec![target]);
    }

    // Each move to a new tip doubles the time until the next one, up to five minutes, so a target
    // whose header is only slow to arrive gets time to deliver it.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stall_timeout_doubles_after_each_move() {
        let (runner, input, _) = seed_scripted_gap();
        let (tip_tx, tip_rx) = watch::channel(B256::random());
        let mut stage = scripted_stage(&runner, HashMap::default(), tip_rx);
        // Every stall timer starts a second before the tip moves.
        wait_pending(&mut stage, input, 1).await;

        for secs in [30, 60, 120, 240, 300, 300] {
            let tip = B256::random();
            tip_tx.send_replace(tip);
            wait_pending(&mut stage, input, secs - 2).await;
            assert_ne!(stage.downloader.targets.last(), Some(&tip));
            wait_pending(&mut stage, input, 2).await;
            assert_eq!(stage.downloader.targets.last(), Some(&tip));
        }

        // An error or unwind clears the download, and the next one starts without the backoff.
        stage.clear_etl_state();
        wait_pending(&mut stage, input, 1).await;
        let tip = B256::random();
        tip_tx.send_replace(tip);
        wait_pending(&mut stage, input, 28).await;
        assert_ne!(stage.downloader.targets.last(), Some(&tip));
        wait_pending(&mut stage, input, 2).await;
        assert_eq!(stage.downloader.targets.last(), Some(&tip));
    }

    /// A stalled download keeps its target while the tip stays, as there is nothing to move to.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test(start_paused = true))]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test(start_paused = true))]
    async fn stalled_download_keeps_its_target_while_the_tip_stays() {
        let (runner, input, _) = seed_scripted_gap();
        let tip = B256::random();
        let (_tip_tx, tip_rx) = watch::channel(tip);
        let mut stage = scripted_stage(&runner, HashMap::default(), tip_rx);

        wait_pending(&mut stage, input, 600).await;
        assert_eq!(stage.downloader.targets, vec![tip]);
    }

    /// Until a tip is set there is no target to keep, so the stage takes the first tip at once.
    #[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
    #[cfg_attr(not(all(feature = "fuzz", dst)), tokio::test)]
    async fn takes_the_first_tip_without_a_stall() {
        let (runner, input, gap) = seed_scripted_gap();
        let target = gap[0].hash();
        let scripts = HashMap::from([(target, VecDeque::from([gap]))]);
        let (tip_tx, tip_rx) = watch::channel(B256::ZERO);
        let mut stage = scripted_stage(&runner, scripts, tip_rx);
        let mut cx = Context::from_waker(Waker::noop());
        assert!(poll_ready(&mut stage, &mut cx, input).is_pending());

        tip_tx.send_replace(target);
        assert_matches!(poll_ready(&mut stage, &mut cx, input), Poll::Ready(Ok(())));
        assert_eq!(stage.downloader.targets, vec![B256::ZERO, target]);
    }
}
