//! Root
//! Includes common helpers for integration tests
//!
//! These tests use the `reth-era-downloader` client to download `.era1` files temporarily
//! and verify that we can correctly read and decompress their data.
//!
//! Files are downloaded from [`MAINNET_URL`] and [`SEPOLIA_URL`].

use alloy_consensus::Header;
use alloy_primitives::U256;
use reqwest::{Client, Url};
use reth_era::{
    common::file_ops::{EraFileType, FileReader},
    e2s::error::E2sError,
    era::file::{EraFile, EraReader},
    era1::file::{Era1File, Era1Reader},
    ere::file::{EreFile, EreReader},
};
use reth_era_downloader::EraClient;
use reth_era_utils::{EraBlockWriter, Ere, ExportBlock};
use reth_ethereum_primitives::{Receipt, TransactionSigned};
use std::{
    collections::HashMap,
    path::PathBuf,
    str::FromStr,
    sync::{Arc, Mutex},
};

use eyre::{eyre, Result};
use tempfile::TempDir;

mod era;
mod era1;
mod ere;

const fn main() {}

/// Mainnet network name
const MAINNET: &str = "mainnet";
/// Default mainnet url
/// for downloading mainnet `.era1` files
const ERA1_MAINNET_URL: &str = "https://era.ithaca.xyz/era1/";

/// Succinct list of mainnet files we want to download
/// from <https://era.ithaca.xyz/era1/>
/// for testing purposes
const ERA1_MAINNET_FILES_NAMES: [&str; 8] = [
    "mainnet-00000-5ec1ffb8.era1",
    "mainnet-00003-d8b8a40b.era1",
    "mainnet-00151-e322efe1.era1",
    "mainnet-00293-0d6c5812.era1",
    "mainnet-00443-ea71b6f9.era1",
    "mainnet-01367-d7efc68f.era1",
    "mainnet-01610-99fdde4b.era1",
    "mainnet-01895-3f81607c.era1",
];

/// Sepolia network name
const SEPOLIA: &str = "sepolia";

/// Default sepolia url
/// for downloading sepolia `.era1` files
const ERA1_SEPOLIA_URL: &str = "https://era.ithaca.xyz/sepolia-era1/";

/// Succinct list of sepolia files we want to download
/// from <https://era.ithaca.xyz/sepolia-era1/>
/// for testing purposes
const ERA1_SEPOLIA_FILES_NAMES: [&str; 4] = [
    "sepolia-00000-643a00f7.era1",
    "sepolia-00074-0e81003c.era1",
    "sepolia-00173-b6924da5.era1",
    "sepolia-00182-a4f0a8a1.era1",
];

const HOODI: &str = "hoodi";

/// Default hoodi url
/// for downloading hoodi `.era` files
/// TODO: to replace with internal era files hosting url
const ERA_HOODI_URL: &str = "https://hoodi.era.nimbus.team/";

/// Succinct list of hoodi files we want to download
/// from <https://hoodi.era.nimbus.team/> //TODO: to replace with internal era files hosting url
/// for testing purposes
const ERA_HOODI_FILES_NAMES: [&str; 4] = [
    "hoodi-00000-212f13fc.era",
    "hoodi-00021-857e418b.era",
    "hoodi-00175-202aaa6d.era",
    "hoodi-00201-0d521fc8.era",
];

/// Default mainnet url
/// for downloading mainnet `.era` files
//TODO: to replace with internal era files hosting url
const ERA_MAINNET_URL: &str = "https://mainnet.era.nimbus.team/";

/// Succinct list of mainnet files we want to download
/// from <https://mainnet.era.nimbus.team/> //TODO: to replace with internal era files hosting url
/// for testing purposes
const ERA_MAINNET_FILES_NAMES: [&str; 8] = [
    "mainnet-00000-4b363db9.era",
    "mainnet-00178-0d0a5290.era",
    "mainnet-00518-4e267a3a.era",
    "mainnet-00780-bb546fec.era",
    "mainnet-01070-7616e3e2.era",
    "mainnet-01267-e3ddc749.era",
    "mainnet-01581-82073d28.era",
    "mainnet-01592-d4dc8b98.era",
];

/// Default mainnet url for downloading mainnet `.erae` files
const ERE_MAINNET_URL: &str = "https://data.ethpandaops.io/erae/mainnet/";

/// Succinct list of mainnet `.erae` files
/// from <https://data.ethpandaops.io/erae/mainnet/>.
///
/// Spread across history and the merge (era ~1896) so both compositions are covered: pre-merge
/// files carry total-difficulty and an accumulator, post-merge files carry neither.
const ERE_MAINNET_FILES_NAMES: [&str; 6] = [
    "mainnet-00000-a6860fef.erae",
    "mainnet-00500-365ebdb8.erae",
    "mainnet-01500-8f81d882.erae",
    "mainnet-01900-34196a7e.erae",
    "mainnet-02500-73f28496.erae",
    "mainnet-02992-d3f7961d.erae",
];

/// Default sepolia url for downloading sepolia `.ere` files
const ERE_SEPOLIA_URL: &str = "https://sepolia.ere.nimbus.team/";

/// Sepolia `.ere` files from <https://sepolia.ere.nimbus.team/>. The merge happens in era 177.
const ERE_SEPOLIA_FILES_NAMES: [&str; 4] = [
    "sepolia-00000-8e3e7dc9.ere",
    "sepolia-00088-b60d6c25.ere",
    "sepolia-00177-db555dec.ere",
    "sepolia-00182-959852e5.ere",
];

/// Default hoodi url for downloading hoodi `.ere` files
const ERE_HOODI_URL: &str = "https://hoodi.ere.nimbus.team/";

/// Hoodi `.ere` files from <https://hoodi.ere.nimbus.team/>.
///
/// Hoodi starts as proof of stake, so no file carries total difficulty or an accumulator, although
/// the genesis block has a difficulty. Prague activates in era 7, era 345 is Osaka, Amsterdam
/// activates in era 515 and era 518 is fully Amsterdam.
const ERE_HOODI_FILES_NAMES: [&str; 5] = [
    "hoodi-00000-6fac6299.ere",
    "hoodi-00007-a8f55e94.ere",
    "hoodi-00345-4249c27b.ere",
    "hoodi-00515-b5ff2948.ere",
    "hoodi-00518-5a45d4f1.ere",
];

/// Utility for downloading `.era` and `.era1` files for tests
/// in a temporary directory and caching them in memory
#[derive(Debug)]
struct EraTestDownloader {
    /// Temporary directory for storing downloaded files
    temp_dir: TempDir,
    /// Cache mapping file names to their paths
    file_cache: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl EraTestDownloader {
    /// Create a new downloader instance with a temporary directory
    async fn new() -> Result<Self> {
        let temp_dir =
            TempDir::new().map_err(|e| eyre!("Failed to create temp directory: {}", e))?;

        Ok(Self { temp_dir, file_cache: Arc::new(Mutex::new(HashMap::new())) })
    }

    /// Download a specific .era1 file by name
    pub(crate) async fn download_file(&self, filename: &str, network: &str) -> Result<PathBuf> {
        // check cache first
        {
            let cache = self.file_cache.lock().unwrap();
            if let Some(path) = cache.get(filename) {
                return Ok(path.clone());
            }
        }

        // check if the filename is supported
        self.validate_filename(filename, network)?;

        let (url, _): (&str, &[&str]) = self.get_network_config(filename, network)?;
        let final_url = Url::from_str(url).map_err(|e| eyre!("Failed to parse URL: {}", e))?;

        let folder = self.temp_dir.path();

        // set up the client
        let mut client = EraClient::new(Client::new(), final_url, folder);
        // Nimbus publishes no checksums for `.ere` files, so download them like `.era` files.
        if url.ends_with(".ere.nimbus.team/") {
            client = client.with_era_type(EraFileType::Era);
        }

        // set up the file list, required before we can download files
        client.fetch_file_list().await.map_err(|e| {
            E2sError::Io(std::io::Error::other(format!("Failed to fetch file list: {e}")))
        })?;

        // create an url for the file
        let file_url = Url::parse(&format!("{url}{filename}"))
            .map_err(|e| eyre!("Failed to parse file URL: {}", e))?;

        // download the file
        let downloaded_path = client
            .download_to_file(file_url)
            .await
            .map_err(|e| eyre!("Failed to download file: {}", e))?;

        // update the cache
        {
            let mut cache = self.file_cache.lock().unwrap();
            cache.insert(filename.to_string(), downloaded_path.to_path_buf());
        }

        Ok(downloaded_path.to_path_buf())
    }

    /// Validate that filename is in the supported list for the network
    fn validate_filename(&self, filename: &str, network: &str) -> Result<()> {
        let (_, supported_files) = self.get_network_config(filename, network)?;

        if !supported_files.contains(&filename) {
            return Err(eyre!(
                "Unknown file: '{}' for network '{}'. Supported files: {:?}",
                filename,
                network,
                supported_files
            ));
        }

        Ok(())
    }

    /// Get network configuration, URL and supported files, based on network and file type
    fn get_network_config(
        &self,
        filename: &str,
        network: &str,
    ) -> Result<(&'static str, &'static [&'static str])> {
        let file_type = EraFileType::from_filename(filename)
            .ok_or_else(|| eyre!("Unknown file extension for: {}", filename))?;

        match (network, file_type) {
            (MAINNET, EraFileType::Era1) => Ok((ERA1_MAINNET_URL, &ERA1_MAINNET_FILES_NAMES[..])),
            (MAINNET, EraFileType::Era) => Ok((ERA_MAINNET_URL, &ERA_MAINNET_FILES_NAMES[..])),
            (MAINNET, EraFileType::Ere) => Ok((ERE_MAINNET_URL, &ERE_MAINNET_FILES_NAMES[..])),
            (SEPOLIA, EraFileType::Era1) => Ok((ERA1_SEPOLIA_URL, &ERA1_SEPOLIA_FILES_NAMES[..])),
            (SEPOLIA, EraFileType::Ere) => Ok((ERE_SEPOLIA_URL, &ERE_SEPOLIA_FILES_NAMES[..])),
            (HOODI, EraFileType::Era) => Ok((ERA_HOODI_URL, &ERA_HOODI_FILES_NAMES[..])),
            (HOODI, EraFileType::Ere) => Ok((ERE_HOODI_URL, &ERE_HOODI_FILES_NAMES[..])),
            _ => Err(eyre!(
                "Unsupported combination: network '{}' with file type '{:?}'",
                network,
                file_type
            )),
        }
    }

    /// Open `.era1` file, downloading it if necessary
    async fn open_era1_file(&self, filename: &str, network: &str) -> Result<Era1File> {
        let path = self.download_file(filename, network).await?;
        Era1Reader::open(&path, network).map_err(|e| eyre!("Failed to open Era1 file: {e}"))
    }

    /// Open `.era` file, downloading it if necessary
    async fn open_era_file(&self, filename: &str, network: &str) -> Result<EraFile> {
        let path = self.download_file(filename, network).await?;
        EraReader::open(&path, network).map_err(|e| eyre!("Failed to open Era1 file: {e}"))
    }

    /// Open `.ere` or `.erae` file, downloading it if necessary
    async fn open_ere_file(&self, filename: &str, network: &str) -> Result<EreFile> {
        let path = self.download_file(filename, network).await?;
        EreReader::open(&path, network).map_err(|e| eyre!("Failed to open ere file: {e}"))
    }
}

// Exports the blocks of a Nimbus file with `reth-era-utils`. The result must match the original,
// apart from the proofs reth omits.
async fn test_ere_file_export(
    downloader: &EraTestDownloader,
    filename: &str,
    network: &str,
) -> Result<()> {
    let nimbus = downloader.open_ere_file(filename, network).await?.group;

    // Start from the total difficulty before the first block. Post-merge files carry none.
    let first = &nimbus.blocks[0];
    let mut total_difficulty = match &first.total_difficulty {
        Some(td) => td.value - first.header.decode_header()?.difficulty,
        None => U256::ZERO,
    };
    let mut blocks = Vec::with_capacity(nimbus.blocks.len());
    for block in &nimbus.blocks {
        let header = block.header.decode_header()?;
        let receipts = block.receipts.as_ref().unwrap().decode_receipts()?;
        total_difficulty += header.difficulty;
        blocks.push(ExportBlock {
            block_hash: header.hash_slow(),
            header,
            body: block.body.decode_body::<TransactionSigned, Header>()?,
            receipts: receipts
                .into_iter()
                .map(|receipt| Receipt {
                    tx_type: receipt.tx_type,
                    success: receipt.status.coerce_status(),
                    cumulative_gas_used: receipt.cumulative_gas_used,
                    logs: receipt.logs,
                })
                .collect(),
            total_difficulty,
        });
    }

    let dir = tempfile::tempdir()?;
    let path = Ere::write_file(network, blocks.len() as u64, &blocks, dir.path())?;
    assert_eq!(path, dir.path().join(filename.replace(".ere", "-noproofs.ere")));

    let exported = EreReader::open(&path, network)?.group;
    assert_eq!(exported.accumulator, nimbus.accumulator);
    assert_eq!(exported.index.component_count(), nimbus.index.component_count() - 1);
    assert_eq!(exported.blocks.len(), nimbus.blocks.len());
    for (exported, nimbus) in exported.blocks.iter().zip(&nimbus.blocks) {
        assert_eq!(exported.header.decompress()?, nimbus.header.decompress()?);
        assert_eq!(exported.body.decompress()?, nimbus.body.decompress()?);
        assert_eq!(
            exported.receipts.as_ref().unwrap().decompress()?,
            nimbus.receipts.as_ref().unwrap().decompress()?
        );
        assert_eq!(
            exported.total_difficulty.as_ref().map(|td| td.value),
            nimbus.total_difficulty.as_ref().map(|td| td.value)
        );
    }
    Ok(())
}
