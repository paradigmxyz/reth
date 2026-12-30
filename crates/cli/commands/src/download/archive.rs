use super::{
    extract::{extract_archive_hashed, stream_archive, CompressionFormat},
    fetch::{
        check_total_size, panic_payload_message, ArchiveAvailability, ArchiveAvailabilityReader,
        ArchiveFetcher,
    },
    manifest::SnapshotArchive,
    planning::{CheckedDownloads, PlannedArchive},
    progress::{
        spawn_progress_display, ArchiveDownloadProgress, ArchiveExtractionProgress,
        ArchiveVerificationProgress, DownloadRequestLimiter, SharedProgress,
    },
    session::{ArchiveProcessContext, DownloadSession},
    verify::{ExtractedHashes, OutputVerifier},
    MAX_DOWNLOAD_RETRIES, RETRY_BACKOFF_SECS,
};
use eyre::Result;
use futures::stream::{self, StreamExt};
use reth_cli_util::cancellation::CancellationToken;
use reth_fs_util as fs;
use std::{
    collections::HashMap,
    io::{BufReader, Read},
    panic::{self, AssertUnwindSafe},
    path::Path,
    sync::Arc,
    thread,
    time::Duration,
};
use tracing::{debug, info, warn};

const DOWNLOAD_CACHE_DIR: &str = ".download-cache";

/// Read buffer between the cached archive and the decompressor, so each read of the growing
/// archive takes the availability lock once per MiB instead of once per decoder read.
const EXTRACTION_READ_BUFFER_SIZE: usize = 1 << 20;

/// Runs all planned modular archive downloads for one command invocation.
///
/// When `resumable` is true, archives download to the cache directory first. Otherwise they
/// stream directly into the extractor.
pub(crate) async fn run_modular_downloads(
    planned_downloads: CheckedDownloads,
    target_dir: &Path,
    static_files_dir: Option<&Path>,
    resumable: bool,
    download_concurrency: usize,
    cancel_token: CancellationToken,
    retry_backoff: Option<Duration>,
) -> Result<()> {
    let download_cache_dir = if resumable {
        let dir = target_dir.join(DOWNLOAD_CACHE_DIR);
        fs::create_dir_all(&dir)?;
        Some(dir)
    } else {
        None
    };

    let shared = SharedProgress::new(
        planned_downloads.total_download_size,
        planned_downloads.total_output_size,
        planned_downloads.total_archives() as u64,
        cancel_token.clone(),
    );
    let session = DownloadSession::new(
        Some(Arc::clone(&shared)),
        Some(DownloadRequestLimiter::new(download_concurrency)),
        cancel_token,
    )
    .with_retry_backoff(retry_backoff);
    let ctx = ArchiveProcessContext::new(
        target_dir.to_path_buf(),
        static_files_dir.map(Path::to_path_buf),
        download_cache_dir,
        session,
    );

    ModularDownloadJob::new(ctx, download_concurrency).run(planned_downloads).await
}

/// Schedules modular archive work for one run of `reth download`.
struct ModularDownloadJob {
    /// Shared paths and session state for each archive in this job.
    ctx: ArchiveProcessContext,
    /// Maximum number of archives processed at once.
    archive_concurrency: usize,
}

impl ModularDownloadJob {
    /// Creates the modular download job for one command run.
    const fn new(ctx: ArchiveProcessContext, archive_concurrency: usize) -> Self {
        Self { ctx, archive_concurrency }
    }

    /// Runs all planned archives and waits for the shared progress task to finish.
    async fn run(self, planned_downloads: CheckedDownloads) -> Result<()> {
        let shared = Arc::clone(
            self.ctx.session().progress().expect("modular downloads always use shared progress"),
        );
        let progress_handle = spawn_progress_display(Arc::clone(&shared));
        for reused in &planned_downloads.reused {
            info!(target: "reth::cli", file = %reused.archive.file_name, component = %reused.component, "Skipping already verified plain files");
            shared.record_reused_archive(
                reused.archive.size.unwrap_or_default(),
                reused.archive.output_size(),
            );
        }
        let ctx = self.ctx.clone();
        let results: Vec<Result<()>> = stream::iter(planned_downloads.pending)
            .map(move |archive| {
                let ctx = ctx.clone();
                async move { Self::process_archive(ctx, archive).await }
            })
            .buffer_unordered(self.archive_concurrency)
            .collect()
            .await;

        shared.done.notify_one();
        let _ = progress_handle.await;

        for result in results {
            result?;
        }

        Ok(())
    }

    /// Runs one archive on the blocking pool so fetch and extraction stay off the async executor.
    async fn process_archive(ctx: ArchiveProcessContext, archive: PlannedArchive) -> Result<()> {
        reth_tasks::spawn_blocking(move || ArchiveProcessor::new(archive, ctx).run()).await??;
        Ok(())
    }
}

/// Explicit retry states for one modular archive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveAttemptState {
    /// Start or restart one full archive attempt.
    RunAttempt,
    /// Check whether the extracted outputs verify.
    VerifyOutputs,
    /// Wait and decide whether another full attempt should run.
    RetryAttempt,
    /// Finish successfully.
    Complete,
    /// Stop with an error after retries are exhausted.
    Fail,
}

/// Processes one modular archive through fetch, extraction, and verification.
struct ArchiveProcessor {
    /// The concrete archive and component being processed.
    archive: PlannedArchive,
    /// Shared paths and session state for this archive attempt.
    ctx: ArchiveProcessContext,
}

impl ArchiveProcessor {
    /// Creates a processor for one archive and the shared download context.
    fn new(archive: PlannedArchive, ctx: ArchiveProcessContext) -> Self {
        Self { archive, ctx }
    }

    /// Runs the archive retry state machine until outputs are verified or retries are exhausted.
    ///
    /// Callers only pass archives that failed the startup reuse check.
    fn run(self) -> Result<()> {
        let archive = self.archive();
        let mode = ArchiveMode::new(&self.ctx)?;
        let format = CompressionFormat::from_url(&archive.file_name)?;
        let mut attempt = 1;
        let mut last_error: Option<eyre::Error> = None;
        let mut state = ArchiveAttemptState::RunAttempt;
        let mut extracted = None;

        loop {
            match state {
                ArchiveAttemptState::RunAttempt => {
                    self.cleanup_outputs();

                    if attempt > 1 {
                        info!(target: "reth::cli",
                            file = %archive.file_name,
                            component = %self.archive.component,
                            attempt,
                            max = MAX_DOWNLOAD_RETRIES,
                            "Retrying archive from scratch"
                        );
                    }

                    match self.run_attempt(mode, format) {
                        Ok(hashes) => {
                            extracted = hashes;
                            state = ArchiveAttemptState::VerifyOutputs;
                        }
                        Err(error) if mode.retries_fetch_errors() => {
                            warn!(target: "reth::cli",
                                file = %archive.file_name,
                                component = %self.archive.component,
                                attempt,
                                err = %format_args!("{error:#}"),
                                "Archive attempt failed, retrying from scratch"
                            );
                            last_error = Some(error);
                            state = ArchiveAttemptState::RetryAttempt;
                        }
                        Err(error) => return Err(error),
                    }
                }
                ArchiveAttemptState::VerifyOutputs => {
                    if self.verify_outputs_with_progress(extracted.as_ref())? {
                        state = ArchiveAttemptState::Complete;
                    } else {
                        warn!(target: "reth::cli", file = %archive.file_name, component = %self.archive.component, attempt, "Archive extracted, but output verification failed, retrying");
                        state = ArchiveAttemptState::RetryAttempt;
                    }
                }
                ArchiveAttemptState::RetryAttempt => {
                    if attempt >= MAX_DOWNLOAD_RETRIES {
                        state = ArchiveAttemptState::Fail;
                    } else {
                        std::thread::sleep(
                            self.ctx.session().retry_delay(Duration::from_secs(RETRY_BACKOFF_SECS)),
                        );
                        attempt += 1;
                        state = ArchiveAttemptState::RunAttempt;
                    }
                }
                ArchiveAttemptState::Complete => return Ok(()),
                ArchiveAttemptState::Fail => {
                    if let Some(error) = last_error {
                        return Err(error.wrap_err(format!(
                            "Failed after {} attempts for {}",
                            MAX_DOWNLOAD_RETRIES, archive.file_name
                        )));
                    }

                    eyre::bail!(
                        "Failed integrity validation after {} attempts for {}",
                        MAX_DOWNLOAD_RETRIES,
                        archive.file_name
                    );
                }
            }
        }
    }

    /// Returns the concrete archive being fetched or verified.
    fn archive(&self) -> &SnapshotArchive {
        &self.archive.archive
    }

    /// Returns the verifier for this archive's output files.
    fn output_verifier(&self) -> OutputVerifier<'_> {
        OutputVerifier::new(self.ctx.target_dir(), self.ctx.static_files_dir())
    }

    /// Removes any partial outputs before a fresh archive attempt.
    fn cleanup_outputs(&self) {
        self.output_verifier().cleanup(&self.archive().output_files);
    }

    /// Executes one archive attempt according to the selected cache-vs-stream mode.
    ///
    /// Returns the hashes of outputs computed while extracting, when the mode computes them.
    fn run_attempt(
        &self,
        mode: ArchiveMode,
        format: CompressionFormat,
    ) -> Result<Option<ExtractedHashes>> {
        mode.execute(self, format)
    }

    /// Downloads the archive into the cache while extracting the downloaded prefix of the cached
    /// file.
    fn run_cached_attempt(&self, format: CompressionFormat) -> Result<Option<ExtractedHashes>> {
        let cache_dir =
            self.ctx.cache_dir().ok_or_else(|| eyre::eyre!("Missing download cache directory"))?;
        let fetcher = ArchiveFetcher::new(
            self.archive().url.clone(),
            cache_dir,
            self.ctx.session().clone(),
            self.archive().size,
        );

        if self.archive.ty == super::manifest::SnapshotComponentType::State {
            debug!(target: "reth::cli", url = %self.archive().url, "Downloading state snapshot archive");
        }

        let availability = ArchiveAvailability::default();
        let (download_result, extraction) = thread::scope(|scope| {
            let extraction = scope.spawn(|| {
                // Stops the download, which no longer has a reader. An unpack failure stops it
                // before extraction waits for the decoder, which may be waiting on the download.
                let mut stopped_download = false;
                // A panic must also stop the download instead of letting it run to completion.
                let result = panic::catch_unwind(AssertUnwindSafe(|| {
                    self.extract_manifest_archive(
                        ArchiveAvailabilityReader::new(&availability),
                        format,
                        || stopped_download = availability.abort(),
                    )
                }))
                .unwrap_or_else(|payload| {
                    Err(eyre::eyre!(
                        "Archive extraction panicked: {}",
                        panic_payload_message(payload)
                    ))
                });
                let stopped_download =
                    stopped_download || (result.is_err() && availability.abort());
                (result, stopped_download)
            });

            let download_result = {
                let _abort_guard = availability.abort_on_drop();
                let mut download_progress =
                    ArchiveDownloadProgress::new(self.ctx.session().progress());
                let result = fetcher.download(Some(&mut download_progress), Some(&availability));
                if let Ok(downloaded) = &result {
                    if download_progress.has_tracked_bytes() {
                        download_progress.complete(downloaded.size);
                    }
                    info!(target: "reth::cli",
                        file = %self.archive().file_name,
                        component = %self.archive.component,
                        size = %super::progress::DownloadProgress::format_size(downloaded.size),
                        "Archive download complete"
                    );
                }
                result
            };
            let extraction = extraction
                .join()
                .unwrap_or_else(|_| (Err(eyre::eyre!("Archive extraction panicked")), false));
            (download_result, extraction)
        });
        fetcher.cleanup_downloaded_files();

        // Report the side that failed first: an aborted download fails extraction and vice versa.
        let (extract_result, extraction_stopped_download) = extraction;
        if extraction_stopped_download {
            return extract_result.map(Some)
        }
        download_result?;
        extract_result.map(Some)
    }

    /// Streams the archive directly into extraction without keeping a cached copy.
    fn run_streaming_attempt(&self, format: CompressionFormat) -> Result<Option<ExtractedHashes>> {
        let _download_progress = ArchiveDownloadProgress::new(self.ctx.session().progress());
        let archive = self.archive();
        stream_archive(&archive.url, self.ctx.session(), |reader, size| {
            if let Some(size) = size {
                check_total_size(archive.size, size)?;
            }
            let Some(expected) = archive.size else {
                return self.extract_manifest_archive(reader, format, || {})
            };
            // A response without a content length must obey the same limit as a cached download.
            let mut limited = reader.take(expected);
            let hashes = self.extract_manifest_archive(&mut limited, format, || {})?;
            // The decoder can stop before the end of the compressed stream.
            let mut buf = [0; 8192];
            while limited.read(&mut buf)? != 0 {}
            check_total_size(archive.size, expected - limited.limit())?;
            eyre::ensure!(
                limited.into_inner().read(&mut [0])? == 0,
                "Archive exceeds declared size of {expected} bytes"
            );
            Ok(hashes)
        })
        .map(Some)
    }

    /// Extracts the declared outputs and computes their hashes for either download mode.
    fn extract_manifest_archive(
        &self,
        reader: impl Read + Send,
        format: CompressionFormat,
        on_unpack_error: impl FnOnce(),
    ) -> Result<ExtractedHashes> {
        let verifier = self.output_verifier();
        let outputs = self
            .archive()
            .output_files
            .iter()
            .map(|output| Ok((verifier.output_path(output)?, output.size)))
            .collect::<Result<HashMap<_, _>>>()?;
        let mut extraction_progress = ArchiveExtractionProgress::new(self.ctx.session().progress());
        let reader = BufReader::with_capacity(EXTRACTION_READ_BUFFER_SIZE, reader);
        let result = extract_archive_hashed(
            reader,
            format,
            self.ctx.target_dir(),
            self.ctx.static_files_dir(),
            outputs,
            Some(&mut extraction_progress),
            on_unpack_error,
        );
        extraction_progress.finish();
        result
    }

    /// Returns `true` if all declared plain outputs verify while updating shared verification
    /// progress. Outputs with a hash in `extracted` are not read back.
    fn verify_outputs_with_progress(&self, extracted: Option<&ExtractedHashes>) -> Result<bool> {
        let mut verification_progress =
            ArchiveVerificationProgress::new(self.ctx.session().progress());
        let verified = self.output_verifier().verify_with_progress(
            &self.archive().output_files,
            Some(&verification_progress),
            extracted,
        )?;
        if verified {
            verification_progress.complete(self.archive().output_size());
        }
        Ok(verified)
    }
}

/// Chooses whether an archive attempt uses the cache or streams directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveMode {
    /// Download the archive to the cache, then extract it.
    Cached,
    /// Stream the archive directly into extraction.
    Streaming,
}

impl ArchiveMode {
    /// Picks the archive mode from the process context.
    fn new(ctx: &ArchiveProcessContext) -> Result<Self> {
        if ctx.cache_dir().is_some() {
            ctx.session().require_request_limiter()?;
            return Ok(Self::Cached)
        }

        Ok(Self::Streaming)
    }

    /// Returns `true` when fetch failures should retry the whole archive attempt.
    const fn retries_fetch_errors(&self) -> bool {
        matches!(self, Self::Cached)
    }

    /// Runs the selected archive mode for a single attempt.
    fn execute(
        &self,
        processor: &ArchiveProcessor,
        format: CompressionFormat,
    ) -> Result<Option<ExtractedHashes>> {
        match self {
            Self::Cached => processor.run_cached_attempt(format),
            Self::Streaming => processor.run_streaming_attempt(format),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::{
            fetch::tests::spawn_response_server,
            manifest::{OutputFileChecksum, SnapshotComponentType},
        },
        *,
    };

    #[test]
    fn streaming_manifest_outputs() -> Result<()> {
        let target = tempfile::tempdir()?;
        let path = target.path().join("state.tar.zst");
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(1);
        for name in ["db/data", "db/extra"] {
            tar.append_data(&mut header, name, &b"x"[..])?;
        }
        let bytes = zstd::encode_all(tar.into_inner()?.as_slice(), 0)?;
        fs::write(&path, &bytes)?;
        let archive = PlannedArchive {
            ty: SnapshotComponentType::State,
            component: "state".into(),
            archive: SnapshotArchive {
                url: url::Url::from_file_path(&path).unwrap().to_string(),
                file_name: "state.tar.zst".into(),
                size: Some(bytes.len() as u64),
                blake3: None,
                output_files: vec![OutputFileChecksum {
                    path: "db/data".into(),
                    size: 1,
                    blake3: blake3::hash(b"x").to_hex().to_string(),
                }],
            },
        };
        let session = DownloadSession::new(None, None, CancellationToken::new())
            .with_retry_backoff(Some(Duration::ZERO));
        let ctx = ArchiveProcessContext::new(target.path().to_path_buf(), None, None, session);
        let mut processor = ArchiveProcessor::new(archive, ctx);
        processor.run_streaming_attempt(CompressionFormat::Zstd)?;
        assert_eq!(fs::read(target.path().join("db/data"))?, b"x");
        assert!(!target.path().join("db/extra").exists());
        processor.archive.archive.size = Some(1);
        let err = processor.run_streaming_attempt(CompressionFormat::Zstd).err().unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "Archive size mismatch: manifest declares 1 bytes, server reported {}",
                bytes.len()
            )
        );
        // A server can omit Content-Length. Check the actual length in both directions.
        let size = bytes.len() as u64;
        let response =
            [b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".as_slice(), &bytes, b"!"].concat();
        processor.archive.archive.url = spawn_response_server(vec![response.leak()]);
        processor.archive.archive.size = Some(size);
        let err = processor.run_streaming_attempt(CompressionFormat::Zstd).err().unwrap();
        assert_eq!(err.to_string(), format!("Archive exceeds declared size of {size} bytes"));

        let response =
            [b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".as_slice(), &bytes].concat();
        processor.archive.archive.url = spawn_response_server(vec![response.leak()]);
        processor.archive.archive.size = Some(size + 1);
        let err = processor.run_streaming_attempt(CompressionFormat::Zstd).err().unwrap();
        assert_eq!(
            err.to_string(),
            format!(
                "Archive size mismatch: manifest declares {} bytes, server reported {size}",
                size + 1
            )
        );
        for declared in [Some(size), None] {
            processor.archive.archive.size = declared;
            processor.run_streaming_attempt(CompressionFormat::Zstd)?;
            assert!(!target.path().join("db/extra").exists());
        }
        Ok(())
    }

    #[test]
    fn output_with_other_size_than_declared_is_not_written() -> Result<()> {
        let target = tempfile::tempdir()?;
        let path = target.path().join("state.tar.zst");
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(4);
        tar.append_data(&mut header, "db/data", &b"data"[..])?;
        let bytes = zstd::encode_all(tar.into_inner()?.as_slice(), 0)?;
        fs::write(&path, &bytes)?;
        let archive = PlannedArchive {
            ty: SnapshotComponentType::State,
            component: "state".into(),
            archive: SnapshotArchive {
                url: url::Url::from_file_path(&path).unwrap().to_string(),
                file_name: "state.tar.zst".into(),
                size: Some(bytes.len() as u64),
                blake3: None,
                output_files: vec![OutputFileChecksum {
                    path: "db/data".into(),
                    size: 1,
                    blake3: blake3::hash(b"d").to_hex().to_string(),
                }],
            },
        };
        let session = DownloadSession::new(None, None, CancellationToken::new())
            .with_retry_backoff(Some(Duration::ZERO));
        let ctx = ArchiveProcessContext::new(target.path().to_path_buf(), None, None, session);
        let processor = ArchiveProcessor::new(archive, ctx);
        let err = processor.run_streaming_attempt(CompressionFormat::Zstd).err().unwrap();
        assert_eq!(
            err.root_cause().to_string(),
            "Archive entry `db/data` has 4 bytes, but the manifest declares 1"
        );
        assert!(!target.path().join("db/data").exists());
        Ok(())
    }
}
