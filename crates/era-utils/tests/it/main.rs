//! Root module for test modules, so that the tests are built into a single binary.

use alloy_consensus::{BlockHeader, Header};
use alloy_primitives::{bytes::Bytes, U256};
use futures_util::{stream, Stream, TryStreamExt};
use reqwest::{Client, IntoUrl};
use reth_era::{
    common::file_ops::FileReader,
    ere::{file::EreReader, types::execution::MAX_BLOCKS_PER_ERE},
};
use reth_era_downloader::{EraMeta, HttpClient};
use reth_era_utils::{EraBlockReader, EraBlockWriter, Ere, ExportBlock};
use reth_ethereum_primitives::{BlockBody, Receipt};
use reth_fs_util as fs;
use std::path::{Path, PathBuf};
use tempfile::tempdir;
use test_case::test_case;
use tokio_util::either::Either;

// Url where the ERA1 files are hosted
const ITHACA_ERA_INDEX_URL: &str = "https://era.ithaca.xyz/era1/index.html";

// The response containing one file that the fake client will return when the index Url is requested
const GENESIS_ITHACA_INDEX_RESPONSE: &[u8] = b"<a href=\"https://era.ithaca.xyz/era1/mainnet-00000-5ec1ffb8.era1\">mainnet-00000-5ec1ffb8.era1</a>";

mod genesis;
mod history;

const fn main() {}

/// An HTTP client that fakes the file list to always show one known file
///
/// but passes all other calls including actual downloads to a real HTTP client
///
/// In that way, only one file is used but downloads are still performed from the original source.
#[derive(Debug, Clone)]
struct ClientWithFakeIndex(Client);

impl HttpClient for ClientWithFakeIndex {
    async fn get<U: IntoUrl + Send + Sync>(
        &self,
        url: U,
    ) -> eyre::Result<impl Stream<Item = eyre::Result<Bytes>> + Send + Sync + Unpin> {
        let url = url.into_url()?;

        match url.as_str() {
            ITHACA_ERA_INDEX_URL => {
                // Create a static stream without boxing
                let stream =
                    stream::iter(vec![Ok(Bytes::from_static(GENESIS_ITHACA_INDEX_RESPONSE))]);
                Ok(Either::Left(stream))
            }
            _ => {
                let response = Client::get(&self.0, url).send().await?;
                let stream = response.bytes_stream().map_err(|e| eyre::Error::new(e));
                Ok(Either::Right(stream))
            }
        }
    }
}

/// Minimal [`EraMeta`] over a local file, used to feed exported files back into the importer.
#[derive(Debug)]
struct FileMeta {
    path: PathBuf,
}

impl FileMeta {
    const fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl EraMeta for FileMeta {
    fn mark_as_processed(&self) -> eyre::Result<()> {
        Ok(())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

// Exporting the blocks of a Nimbus file must give the same file, minus the proofs reth omits.
#[test_case("hoodi", "hoodi-00000-6fac6299"; "hoodi_0_pos_genesis")]
#[test_case("hoodi", "hoodi-00007-a8f55e94"; "hoodi_7_prague")]
#[test_case("mainnet", "mainnet-00000-a6860fef"; "mainnet_0_pre_merge")]
#[reth_concurrency::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "download intensive"]
async fn exported_ere_file_matches_nimbus(network: &str, name: &str) {
    let dir = tempdir().unwrap();
    let nimbus_path = dir.path().join(format!("{name}.ere"));
    let url = format!("https://{network}.ere.nimbus.team/{name}.ere");
    let response = reqwest::get(url).await.unwrap().error_for_status().unwrap();
    fs::write(&nimbus_path, response.bytes().await.unwrap()).unwrap();

    let mut total_difficulty = U256::ZERO;
    let meta = FileMeta::new(nimbus_path.clone());
    let blocks: Vec<_> = <Ere as EraBlockReader<Header, BlockBody, Receipt>>::blocks(&meta, true)
        .unwrap()
        .map(|block| {
            let (header, body, receipts) = block.unwrap();
            total_difficulty += header.difficulty();
            ExportBlock {
                block_hash: header.hash_slow(),
                header,
                body,
                receipts: receipts.unwrap(),
                total_difficulty,
            }
        })
        .collect();
    let path = Ere::write_file(network, MAX_BLOCKS_PER_ERE as u64, &blocks, dir.path()).unwrap();
    assert_eq!(path, dir.path().join(format!("{name}-noproofs.ere")));

    let nimbus = EreReader::open(&nimbus_path, network).unwrap().group;
    let exported = EreReader::open(&path, network).unwrap().group;
    assert_eq!(exported.accumulator, nimbus.accumulator);
    assert_eq!(exported.index.component_count(), nimbus.index.component_count() - 1);
    assert_eq!(exported.blocks.len(), nimbus.blocks.len());
    for (exported, nimbus) in exported.blocks.iter().zip(&nimbus.blocks) {
        assert_eq!(exported.header.decompress().unwrap(), nimbus.header.decompress().unwrap());
        assert_eq!(exported.body.decompress().unwrap(), nimbus.body.decompress().unwrap());
        assert_eq!(
            exported.receipts.as_ref().unwrap().decompress().unwrap(),
            nimbus.receipts.as_ref().unwrap().decompress().unwrap()
        );
        assert_eq!(
            exported.total_difficulty.as_ref().map(|td| td.value),
            nimbus.total_difficulty.as_ref().map(|td| td.value)
        );
    }
}
