//! Roundtrip tests for `.era` files.
//!
//! These tests verify the full lifecycle of era files by:
//! - Reading files from their original source
//! - Decompressing their contents
//! - Re-compressing the data
//! - Writing the data back to a new file
//! - Confirming that all original data is preserved throughout the process
//!
//!
//! Only a couple of era files are downloaded from `https://mainnet.era.nimbus.team/` for mainnet
//! and `https://hoodi.era.nimbus.team/` for hoodi to keep the tests efficient.

use reth_era::{
    common::file_ops::{EraFileFormat, EraFileId, StreamReader, StreamWriter},
    era::{
        file::{EraFile, EraReader, EraWriter},
        types::{
            consensus::{CompressedBeaconState, CompressedSignedBeaconBlock},
            group::EraGroup,
        },
    },
};
use reth_ethereum_primitives::TransactionSigned;
use std::io::Cursor;

use crate::{EraTestDownloader, HOODI, MAINNET};

// Helper function to test roundtrip compression/encoding for a specific file
async fn test_era_file_roundtrip(
    downloader: &EraTestDownloader,
    filename: &str,
    network: &str,
) -> eyre::Result<()> {
    println!("\nTesting roundtrip for file: {filename}");

    let original_file = downloader.open_era_file(filename, network).await?;
    let original_bytes = std::fs::read(downloader.download_file(filename, network).await?)?;

    // The hash isn't derived on read, so only the era number can match the file name.
    let era_number: u64 = filename.split('-').nth(1).expect("era number in file name").parse()?;
    assert_eq!(original_file.id.era_number(), era_number, "{filename} read back as another era");

    if original_file.group.is_genesis() {
        println!("Genesis era detected, using special handling");
        assert_eq!(original_file.group.blocks.len(), 0, "Genesis should have no blocks");
        assert!(
            original_file.group.slot_index.is_none(),
            "Genesis should not have block slot index"
        );

        let state_data = original_file.group.era_state.decompress()?;
        println!("  Genesis state decompressed: {} bytes", state_data.len());

        // File roundtrip test
        let mut buffer = Vec::new();
        {
            let mut writer = EraWriter::new(&mut buffer);
            writer.write_file(&original_file)?;
        }
        assert!(buffer == original_bytes, "{filename} should be byte-identical after rewrite");

        let reader = EraReader::new(Cursor::new(&buffer));
        let roundtrip_file = reader.read(network.to_string())?;

        assert_eq!(
            original_file.group.era_state.decompress()?,
            roundtrip_file.group.era_state.decompress()?,
            "Genesis state data should be identical after roundtrip"
        );

        println!("Genesis era verified successfully");
        return Ok(());
    }

    // non genesis start
    let original_state_data = original_file.group.era_state.decompress()?;

    let mut buffer = Vec::new();
    {
        let mut writer = EraWriter::new(&mut buffer);
        writer.write_file(&original_file)?;
    }
    assert!(buffer == original_bytes, "{filename} should be byte-identical after rewrite");

    // Read back from buffer
    let reader = EraReader::new(Cursor::new(&buffer));
    let roundtrip_file = reader.read(network.to_string())?;

    assert_eq!(
        original_file.id.network_name, roundtrip_file.id.network_name,
        "Network name should match after roundtrip"
    );
    assert_eq!(
        original_file.id.start_slot, roundtrip_file.id.start_slot,
        "Start slot should match after roundtrip"
    );
    assert_eq!(
        original_file.group.blocks.len(),
        roundtrip_file.group.blocks.len(),
        "Block count should match after roundtrip"
    );

    // Select a few blocks to test
    let test_block_indices = [
        0,                                    // First block
        original_file.group.blocks.len() / 2, // Middle block
        original_file.group.blocks.len() - 1, // Last block
    ];

    // Test individual beacon blocks
    for &block_idx in &test_block_indices {
        let original_block = &original_file.group.blocks[block_idx];
        let roundtrip_block = &roundtrip_file.group.blocks[block_idx];

        let original_block_data = original_block.decompress()?;
        let roundtrip_block_data = roundtrip_block.decompress()?;

        // Verify file roundtrip preserves data
        assert_eq!(
            original_block_data, roundtrip_block_data,
            "Block {block_idx} data should be identical after file roundtrip"
        );

        // Verify compression roundtrip
        let recompressed_block = CompressedSignedBeaconBlock::from_ssz(&original_block_data)?;
        let recompressed_block_data = recompressed_block.decompress()?;

        assert_eq!(
            original_block_data, recompressed_block_data,
            "Block {block_idx} should be identical after re-compression cycle"
        );

        // The embedded execution block must decode on real data (post-merge slots yield `Some`,
        // pre-merge slots `None`) and be identical across the re-compression cycle.
        let original_exec = original_block.decode_execution_block::<TransactionSigned>()?;
        let recompressed_exec = recompressed_block.decode_execution_block::<TransactionSigned>()?;

        assert_eq!(
            original_exec, recompressed_exec,
            "Block {block_idx} execution block should be identical after re-compression cycle"
        );
    }

    let roundtrip_state_data = roundtrip_file.group.era_state.decompress()?;

    assert_eq!(
        original_state_data, roundtrip_state_data,
        "Era state data should be identical after roundtrip"
    );

    let recompressed_state = CompressedBeaconState::from_ssz(&roundtrip_state_data)?;
    let recompressed_state_data = recompressed_state.decompress()?;

    assert_eq!(
        original_state_data, recompressed_state_data,
        "Era state data should be identical after re-compression cycle"
    );

    let recompressed_blocks: Vec<CompressedSignedBeaconBlock> = roundtrip_file
        .group
        .blocks
        .iter()
        .map(|block| {
            let data = block.decompress()?;
            CompressedSignedBeaconBlock::from_ssz(&data)
        })
        .collect::<Result<Vec<_>, _>>()?;

    let new_group = if let Some(ref block_index) = roundtrip_file.group.slot_index {
        EraGroup::with_block_index(
            recompressed_blocks,
            recompressed_state,
            block_index.clone(),
            roundtrip_file.group.state_slot_index.clone(),
        )
    } else {
        EraGroup::new(
            recompressed_blocks,
            recompressed_state,
            roundtrip_file.group.state_slot_index,
        )
    };

    let new_file = EraFile::new(new_group, roundtrip_file.id);

    let mut reconstructed_buffer = Vec::new();
    {
        let mut writer = EraWriter::new(&mut reconstructed_buffer);
        writer.write_file(&new_file)?;
    }

    let reader = EraReader::new(Cursor::new(&reconstructed_buffer));
    let reconstructed_file = reader.read(network.to_string())?;

    assert_eq!(
        original_file.group.blocks.len(),
        reconstructed_file.group.blocks.len(),
        "Block count should match after full reconstruction"
    );

    // Verify all reconstructed blocks match
    for (idx, (orig, recon)) in
        original_file.group.blocks.iter().zip(reconstructed_file.group.blocks.iter()).enumerate()
    {
        assert_eq!(
            orig.decompress()?,
            recon.decompress()?,
            "Block {idx} should match after full reconstruction"
        );
    }

    // Verify reconstructed state matches
    assert_eq!(
        original_state_data,
        reconstructed_file.group.era_state.decompress()?,
        "State should match after full reconstruction"
    );

    println!("File {filename} roundtrip successful");
    Ok(())
}

#[test_case::test_case("mainnet-00000-4b363db9.era"; "era_roundtrip_mainnet_0")]
#[test_case::test_case("mainnet-00178-0d0a5290.era"; "era_roundtrip_mainnet_178")]
#[test_case::test_case("mainnet-01070-7616e3e2.era"; "era_roundtrip_mainnet_1070")]
#[test_case::test_case("mainnet-01267-e3ddc749.era"; "era_roundtrip_mainnet_1267")]
#[test_case::test_case("mainnet-01592-d4dc8b98.era"; "era_roundtrip_mainnet_1592")]
#[reth_concurrency::test(flavor = "multi_thread")]
#[ignore = "download intensive"]
async fn test_roundtrip_compression_encoding_mainnet(filename: &str) -> eyre::Result<()> {
    let downloader = EraTestDownloader::new().await?;
    test_era_file_roundtrip(&downloader, filename, MAINNET).await
}

#[test_case::test_case("hoodi-00000-212f13fc.era"; "era_roundtrip_hoodi_0")]
#[test_case::test_case("hoodi-00021-857e418b.era"; "era_roundtrip_hoodi_21")]
#[test_case::test_case("hoodi-00175-202aaa6d.era"; "era_roundtrip_hoodi_175")]
#[test_case::test_case("hoodi-00201-0d521fc8.era"; "era_roundtrip_hoodi_201")]
#[reth_concurrency::test(flavor = "multi_thread")]
#[ignore = "download intensive"]
async fn test_roundtrip_compression_encoding_hoodi(filename: &str) -> eyre::Result<()> {
    let downloader = EraTestDownloader::new().await?;
    test_era_file_roundtrip(&downloader, filename, HOODI).await
}
