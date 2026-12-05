//! Polling installed log filters through the RPC handlers with an in-memory provider.

#![expect(missing_docs, reason = "Criterion generates an undocumented benchmark entry point")]

use alloy_consensus::Header;
use alloy_primitives::Address;
use alloy_rpc_types_eth::{Filter, FilterChanges};
use criterion::{criterion_group, criterion_main, BatchSize, BenchmarkId, Criterion};
use reth_ethereum_primitives::EthPrimitives;
use reth_evm_ethereum::EthEvmConfig;
use reth_network_api::noop::NoopNetwork;
use reth_provider::test_utils::MockEthProvider;
use reth_rpc::{EthApiBuilder, EthFilter};
use reth_rpc_eth_api::EthFilterApiServer;
use reth_tasks::Runtime;
use reth_transaction_pool::test_utils::testing_pool;

fn installed_log_filters(c: &mut Criterion) {
    let runtime = Runtime::test();
    let provider = MockEthProvider::<EthPrimitives>::default();
    let genesis = Header::default();
    let mut parent_hash = genesis.hash_slow();
    let mut number = genesis.number;
    provider.add_header(parent_hash, genesis);
    let handler = runtime.handle().block_on(async {
        let api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::mainnet(),
        )
        .task_spawner(runtime.clone())
        .build();
        EthFilter::new(api, Default::default(), runtime.clone())
    });

    let mut group = c.benchmark_group("installed_log_filters");
    for count in [1, 16, 64] {
        let addresses = (1..=count).map(Address::with_last_byte).collect::<Vec<_>>();
        let id = runtime
            .handle()
            .block_on(handler.new_filter(Filter::new().address(addresses)))
            .unwrap();
        group.bench_function(BenchmarkId::new("eth_getFilterLogs", count), |b| {
            b.iter(|| runtime.handle().block_on(handler.filter_logs(id.clone())).unwrap())
        });

        // Consume the current head so every timed poll scans exactly one new header.
        runtime.handle().block_on(handler.filter_changes(id.clone())).unwrap();
        group.bench_function(BenchmarkId::new("eth_getFilterChanges", count), |b| {
            b.iter_batched(
                || {
                    number += 1;
                    let header = Header { number, parent_hash, ..Default::default() };
                    parent_hash = header.hash_slow();
                    // Keep the mock provider's linear header lookup constant in cost.
                    provider.headers.lock().clear();
                    provider.add_header(parent_hash, header);
                },
                |()| {
                    let changes =
                        runtime.handle().block_on(handler.filter_changes(id.clone())).unwrap();
                    assert!(matches!(changes, FilterChanges::Logs(logs) if logs.is_empty()));
                },
                BatchSize::PerIteration,
            )
        });
        runtime.handle().block_on(handler.uninstall_filter(id)).unwrap();
    }
    group.finish();
}

criterion_group!(benches, installed_log_filters);
criterion_main!(benches);
