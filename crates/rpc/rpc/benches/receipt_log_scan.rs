//! In-memory receipt scans including construction of matching RPC logs.

#![expect(missing_docs, reason = "Criterion generates an undocumented benchmark entry point")]

use alloy_consensus::Header;
use alloy_network::Ethereum;
use alloy_primitives::{address, b256, Log, B256};
use alloy_rpc_types_eth::Filter;
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion};
use reth_chainspec::MAINNET;
use reth_ethereum_primitives::Receipt;
use reth_evm_ethereum::EthEvmConfig;
use reth_primitives_traits::SealedHeader;
use reth_rpc_convert::RpcConverter;
use reth_rpc_eth_types::{
    logs_utils::append_matching_block_logs_with, receipt::EthReceiptConverter,
};
use std::hint::black_box;

fn receipt_log_scan(c: &mut Criterion) {
    // Replay log arrays from Alloy's RPC receipt and Tenderly trace fixtures eight times.
    let fixtures: Vec<Vec<Log>> =
        serde_json::from_str(include_str!("fixtures/receipt_logs.json")).unwrap();
    let receipts: Vec<_> = fixtures
        .iter()
        .cycle()
        .take(96)
        .map(|logs| Receipt { success: true, logs: logs.clone(), ..Default::default() })
        .collect();
    let hashes: Vec<_> = (0..receipts.len()).map(|i| B256::with_last_byte(i as u8)).collect();
    let header = Header {
        number: 23_000_000,
        timestamp: 1_700_000_000,
        logs_bloom: receipts.iter().flat_map(|receipt| &receipt.logs).collect(),
        ..Default::default()
    };
    let header = SealedHeader::seal_slow(header);
    let converter =
        RpcConverter::<Ethereum, EthEvmConfig, _>::new(EthReceiptConverter::new(MAINNET.clone()));
    let transfer = b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");
    let weth = address!("c02aaa39b223fe8d0a0e5c4f27ead9083c756cc2");
    let four_events = [
        b256!("8c5be1e5ebec7d5bd14f71427d1e84f3dd0314c0f7b2291e5b200ac8c7c3b925"),
        b256!("e1fffcc4923d04b559f4d29a8bfc6cda04eb5b0d3c460751c2402c5c5cc9109c"),
        b256!("4736edcab43476194077e25fadaf13bbfb18c7db442202d616b41fd1d549dc9c"),
        transfer,
    ];
    let mut group = c.benchmark_group("receipt_log_scan");
    for (case, filter, hits) in [
        ("wildcard", Filter::new(), 168),
        ("transfer", Filter::new().event_signature(transfer), 72),
        ("weth_transfer", Filter::new().address(weth).event_signature(transfer), 16),
        ("four_events", Filter::new().event_signature(four_events.to_vec()), 112),
    ] {
        let alloy_scan = || {
            let mut logs = Vec::new();
            black_box(&filter).append_matching_block_logs(
                &mut logs,
                header.num_hash(),
                header.timestamp,
                hashes.iter().copied().zip(black_box(&receipts)),
                false,
            );
            logs
        };
        let reth_scan = || {
            let mut logs = Vec::new();
            append_matching_block_logs_with(
                &mut logs,
                &converter,
                black_box(&filter),
                &header,
                black_box(&receipts),
                false,
                |i| Ok(Some(hashes[i])),
            )
            .unwrap();
            logs
        };
        let logs = alloy_scan();
        assert_eq!(logs.len(), hits);
        assert_eq!(logs, reth_scan());
        group.bench_function(BenchmarkId::new("alloy", case), |b| b.iter(alloy_scan));
        group.bench_function(BenchmarkId::new("reth", case), |b| b.iter(reth_scan));
    }
    group.finish();
}

criterion_group!(benches, receipt_log_scan);
criterion_main!(benches);
