//! Export tests for `.ere` files.
//!
//! These tests download `.ere` files from Nimbus, export their blocks with `reth-era-utils` and
//! verify that the result matches the original, apart from the proofs reth omits.

use alloy_consensus::Header;
use alloy_primitives::U256;
use reth_era::{common::file_ops::FileReader, ere::file::EreReader};
use reth_era_utils::{EraBlockWriter, Ere, ExportBlock};
use reth_ethereum_primitives::{Receipt, TransactionSigned};

use crate::{EraTestDownloader, HOODI, MAINNET, SEPOLIA};

// Helper function to export the blocks of a specific file and compare both files
async fn test_ere_file_export(
    downloader: &EraTestDownloader,
    filename: &str,
    network: &str,
) -> eyre::Result<()> {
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

#[test_case::test_case("mainnet-00000-a6860fef.ere"; "ere_export_mainnet_0_premerge")]
#[reth_concurrency::test(flavor = "multi_thread")]
#[ignore = "download intensive"]
async fn test_export_matches_nimbus_mainnet(filename: &str) -> eyre::Result<()> {
    let downloader = EraTestDownloader::new().await?;
    test_ere_file_export(&downloader, filename, MAINNET).await
}

#[test_case::test_case("sepolia-00000-8e3e7dc9.ere"; "ere_export_sepolia_0_premerge")]
#[test_case::test_case("sepolia-00088-b60d6c25.ere"; "ere_export_sepolia_88_premerge")]
#[test_case::test_case("sepolia-00177-db555dec.ere"; "ere_export_sepolia_177_merge")]
#[test_case::test_case("sepolia-00182-959852e5.ere"; "ere_export_sepolia_182_postmerge")]
#[reth_concurrency::test(flavor = "multi_thread")]
#[ignore = "download intensive"]
async fn test_export_matches_nimbus_sepolia(filename: &str) -> eyre::Result<()> {
    let downloader = EraTestDownloader::new().await?;
    test_ere_file_export(&downloader, filename, SEPOLIA).await
}

#[test_case::test_case("hoodi-00000-6fac6299.ere"; "ere_export_hoodi_0_pos_genesis")]
#[test_case::test_case("hoodi-00007-a8f55e94.ere"; "ere_export_hoodi_7_prague")]
#[test_case::test_case("hoodi-00345-4249c27b.ere"; "ere_export_hoodi_345_osaka")]
#[test_case::test_case("hoodi-00515-b5ff2948.ere"; "ere_export_hoodi_515_amsterdam")]
#[reth_concurrency::test(flavor = "multi_thread")]
#[ignore = "download intensive"]
async fn test_export_matches_nimbus_hoodi(filename: &str) -> eyre::Result<()> {
    let downloader = EraTestDownloader::new().await?;
    test_ere_file_export(&downloader, filename, HOODI).await
}
