//! Shared fixtures for the network integration tests.

use alloy_consensus::Header;
use alloy_eips::eip1559::{ETHEREUM_BLOCK_GAS_LIMIT_30M, MIN_PROTOCOL_BASE_FEE};
use alloy_primitives::U256;
use reth_chainspec::MAINNET;
use reth_ethereum_forks::mainnet::MAINNET_OSAKA_TIMESTAMP;
use reth_ethereum_primitives::Block;
use reth_provider::test_utils::{ExtendedAccount, MockEthProvider};
use reth_transaction_pool::{
    test_utils::TransactionGenerator, EthPooledTransaction, PoolTransaction,
};
use std::time::Duration;

/// How long a test may wait for a condition, e.g. a session or an announcement.
const TIMEOUT: Duration = Duration::from_secs(30);

/// Returns a transaction from a new sender that is funded in the provider.
pub(crate) fn funded_transaction(provider: &MockEthProvider) -> EthPooledTransaction {
    let tx = TransactionGenerator::with_num_signers(rand::rng(), 1).gen_eip1559_pooled();
    provider.add_account(tx.sender(), ExtendedAccount::new(0, U256::from(100_000_000)));
    tx
}

/// Returns transactions from distinct new senders that are funded in the provider.
pub(crate) fn funded_transactions(
    provider: &MockEthProvider,
    count: usize,
) -> Vec<EthPooledTransaction> {
    (0..count).map(|_| funded_transaction(provider)).collect()
}

/// Returns a provider whose tip is at Osaka, so pools accept EIP-7594 sidecars.
pub(crate) fn osaka_provider() -> MockEthProvider {
    let provider = MockEthProvider::default().with_genesis_block();
    let tip = Header {
        number: 1,
        parent_hash: MAINNET.genesis_hash(),
        timestamp: MAINNET_OSAKA_TIMESTAMP,
        gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
        base_fee_per_gas: Some(MIN_PROTOCOL_BASE_FEE),
        excess_blob_gas: Some(0),
        blob_gas_used: Some(0),
        ..Default::default()
    };
    provider.add_block(tip.hash_slow(), Block { header: tip, body: Default::default() });
    provider
}

/// Polls `f` until it returns `Some`, panicking if `condition` is not met within [`TIMEOUT`].
pub(crate) async fn poll_until<T>(condition: &str, mut f: impl AsyncFnMut() -> Option<T>) -> T {
    reth_concurrency::_async::time::timeout(TIMEOUT, async {
        loop {
            if let Some(value) = f().await {
                return value
            }
            reth_concurrency::_async::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {condition}"))
}
