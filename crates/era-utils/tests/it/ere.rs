//! Checks exported `.ere` files against the ones published by Nimbus.

use crate::FileMeta;
use alloy_consensus::{BlockHeader, Header};
use alloy_primitives::U256;
use reth_era::{
    common::file_ops::FileReader,
    ere::{file::EreReader, types::execution::MAX_BLOCKS_PER_ERE},
};
use reth_era_utils::{EraBlockReader, EraBlockWriter, Ere, ExportBlock};
use reth_ethereum_primitives::{BlockBody, Receipt};
use reth_fs_util as fs;
use tempfile::tempdir;
use test_case::test_case;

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
