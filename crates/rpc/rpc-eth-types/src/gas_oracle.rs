//! An implementation of the eth gas price oracle, used for providing gas price estimates based on
//! previous blocks.

use super::{EthApiError, EthResult, EthStateCache, RpcInvalidTransactionError};
use alloy_consensus::{constants::GWEI_TO_WEI, BlockHeader, Transaction, TxReceipt};
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{map::FbBuildHasher, B256, U256};
use alloy_rpc_types_eth::BlockId;
use derive_more::{Deref, DerefMut, From, Into};
use itertools::Itertools;
use parking_lot::RwLock;
use reth_lru::LruMap;
use reth_primitives_traits::{Block, RecoveredBlock};
use reth_rpc_server_types::{
    constants,
    constants::gas_oracle::{
        DEFAULT_GAS_PRICE_BLOCKS, DEFAULT_GAS_PRICE_PERCENTILE, DEFAULT_IGNORE_GAS_PRICE,
        DEFAULT_MAX_GAS_PRICE, MAX_HEADER_HISTORY, MAX_REWARD_PERCENTILE_COUNT, SAMPLE_NUMBER,
    },
};
use reth_storage_api::{BlockReaderIdExt, NodePrimitivesProvider};
use serde::{Deserialize, Serialize};
use std::fmt::{self, Debug, Formatter};
use tokio::sync::Mutex;
use tracing::warn;

/// The default gas limit for `eth_call` and adjacent calls. See
/// [`RPC_DEFAULT_GAS_CAP`](constants::gas_oracle::RPC_DEFAULT_GAS_CAP).
pub const RPC_DEFAULT_GAS_CAP: GasCap = GasCap(constants::gas_oracle::RPC_DEFAULT_GAS_CAP);

/// Settings for the [`GasPriceOracle`]
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GasPriceOracleConfig {
    /// The number of populated blocks to produce the gas price estimate
    pub blocks: u32,

    /// The percentile of gas prices to use for the estimate
    pub percentile: u32,

    /// The maximum number of headers to keep in the cache
    pub max_header_history: u64,

    /// The maximum number of blocks for estimating gas price
    pub max_block_history: u64,

    /// The maximum number for reward percentiles.
    ///
    /// RPC decoding also caps arrays at [`MAX_REWARD_PERCENTILE_COUNT`], even when this
    /// configured limit is higher. Internal callers are checked against this configured value.
    ///
    /// This effectively limits how many transactions and receipts are fetched to compute the
    /// reward percentile.
    pub max_reward_percentile_count: u64,

    /// The default gas price to use if there are no blocks to use
    pub default_suggested_fee: Option<U256>,

    /// The maximum gas price to use for the estimate
    pub max_price: Option<U256>,

    /// The minimum gas price, under which the sample will be ignored
    pub ignore_price: Option<U256>,
}

impl Default for GasPriceOracleConfig {
    fn default() -> Self {
        Self {
            blocks: DEFAULT_GAS_PRICE_BLOCKS,
            percentile: DEFAULT_GAS_PRICE_PERCENTILE,
            max_header_history: MAX_HEADER_HISTORY,
            max_block_history: MAX_HEADER_HISTORY,
            max_reward_percentile_count: MAX_REWARD_PERCENTILE_COUNT,
            default_suggested_fee: None,
            max_price: Some(DEFAULT_MAX_GAS_PRICE),
            ignore_price: Some(DEFAULT_IGNORE_GAS_PRICE),
        }
    }
}

/// Calculates a gas price depending on recent blocks.
#[derive(Debug)]
pub struct GasPriceOracle<Provider>
where
    Provider: NodePrimitivesProvider,
{
    /// The type used to subscribe to block events and get block info
    provider: Provider,
    /// The cache for blocks
    cache: EthStateCache<Provider::Primitives>,
    /// The config for the oracle
    oracle_config: GasPriceOracleConfig,
    /// The price under which the sample will be ignored.
    ignore_price: Option<u128>,
    /// The latest calculated price and the hash of the block it was calculated for, `None` until
    /// the first calculation.
    ///
    /// Kept outside of the async mutex so that a price that is already cached for the current head
    /// can be served without waiting on a concurrent computation.
    last_price: RwLock<Option<GasPriceOracleResult>>,
    /// Cache of the lowest effective tip values of recent blocks.
    lowest_effective_tip_cache: Mutex<EffectiveTipLruCache>,
}

impl<Provider> GasPriceOracle<Provider>
where
    Provider: BlockReaderIdExt + NodePrimitivesProvider,
{
    /// Creates and returns the [`GasPriceOracle`].
    pub fn new(
        provider: Provider,
        mut oracle_config: GasPriceOracleConfig,
        cache: EthStateCache<Provider::Primitives>,
    ) -> Self {
        // sanitize the percentile to be less than 100
        if oracle_config.percentile > 100 {
            warn!(prev_percentile = ?oracle_config.percentile, "Invalid configured gas price percentile, assuming 100.");
            oracle_config.percentile = 100;
        }
        let ignore_price = oracle_config.ignore_price.map(|price| price.saturating_to());

        // this is the number of blocks that we will cache the values for
        let cached_values = (oracle_config.blocks * 5).max(oracle_config.max_block_history as u32);
        let last_price = RwLock::new(None);
        let lowest_effective_tip_cache = Mutex::new(EffectiveTipLruCache(LruMap::with_hasher(
            cached_values,
            Default::default(),
        )));

        Self {
            provider,
            oracle_config,
            cache,
            ignore_price,
            last_price,
            lowest_effective_tip_cache,
        }
    }

    /// Returns the configuration of the gas price oracle.
    pub const fn config(&self) -> &GasPriceOracleConfig {
        &self.oracle_config
    }

    /// Suggests a gas price estimate based on recent blocks, using the configured percentile.
    pub async fn suggest_tip_cap(&self) -> EthResult<U256> {
        // fast path: the price for the current head is already cached
        if let Some(price) = self.cached_price(self.provider.chain_info()?.best_hash) {
            return Ok(price)
        }

        let header = self
            .provider
            .sealed_header_by_number_or_tag(BlockNumberOrTag::Latest)?
            .ok_or(EthApiError::HeaderNotFound(BlockId::latest()))?;

        let mut tip_cache = self.lowest_effective_tip_cache.lock().await;

        // another task may have computed the price for this head while we waited for the lock
        if let Some(price) = self.cached_price(header.hash()) {
            return Ok(price)
        }

        // if all responses are empty, then we can return a maximum of 2*check_block blocks' worth
        // of prices
        //
        // we only return more than check_block blocks' worth of prices if one or more return empty
        // transactions
        let mut current_hash = header.hash();
        let mut results = Vec::new();
        let mut populated_blocks = 0;

        // we only check a maximum of 2 * max_block_history, or the number of blocks in the chain
        let max_blocks = header.number().min(self.oracle_config.max_block_history * 2);

        for _ in 0..max_blocks {
            // Check if current hash is in cache
            let (parent_hash, block_values) = if let Some(vals) = tip_cache.get(&current_hash) {
                vals.to_owned()
            } else {
                // Otherwise we fetch it using get_block_values
                let (parent_hash, block_values) = self
                    .get_block_values(current_hash)
                    .await?
                    .ok_or(EthApiError::HeaderNotFound(current_hash.into()))?;
                tip_cache.insert(current_hash, (parent_hash, block_values.clone()));
                (parent_hash, block_values)
            };

            if block_values.is_empty() {
                // For empty blocks, use zero gas price to signal no demand
                results.push(U256::ZERO);
            } else {
                results.extend(block_values);
                populated_blocks += 1;
            }

            // break when we have enough populated blocks
            if populated_blocks >= self.oracle_config.blocks {
                break
            }

            current_hash = parent_hash;
        }

        // sort results then take the configured percentile result
        let mut price = if results.is_empty() {
            self.last_price.read().as_ref().map(|last| last.price).unwrap_or_else(|| {
                self.oracle_config
                    .default_suggested_fee
                    .unwrap_or_else(|| GasPriceOracleResult::default().price)
            })
        } else {
            results.sort_unstable();
            *results.get((results.len() - 1) * self.oracle_config.percentile as usize / 100).expect(
                "gas price index is a percent of nonzero array length, so a value always exists",
            )
        };

        // constrain to the max price
        if let Some(max_price) = self.oracle_config.max_price &&
            price > max_price
        {
            price = max_price;
        }

        *self.last_price.write() = Some(GasPriceOracleResult { block_hash: header.hash(), price });

        Ok(price)
    }

    /// Returns the parent hash and up to [`SAMPLE_NUMBER`] of the block's lowest effective tips
    /// in ascending order. Excludes transactions from the beneficiary and tips below
    /// `ignore_price`. Returns `None` if the block cannot be found.
    async fn get_block_values(&self, block_hash: B256) -> EthResult<Option<(B256, Vec<U256>)>> {
        // check the cache (this will hit the disk if the block is not cached)
        let Some(block) = self.cache.get_recovered_block(block_hash).await? else {
            return Ok(None)
        };

        Ok(Some((block.parent_hash(), sample_block_tips(&block, self.ignore_price)?)))
    }

    /// Suggests a max priority fee value using a simplified and more predictable algorithm
    /// appropriate for chains like Optimism with a single known block builder.
    ///
    /// It returns either:
    /// - The minimum suggested priority fee when blocks have capacity
    /// - 10% above the median effective priority fee from the last block when at capacity
    ///
    /// A block is considered at capacity if its total gas used plus the maximum single transaction
    /// gas would exceed the block's gas limit.
    pub async fn op_suggest_tip_cap(&self, min_suggested_priority_fee: U256) -> EthResult<U256> {
        // fast path: the price for the current head is already cached
        if let Some(price) = self.cached_price(self.provider.chain_info()?.best_hash) {
            return Ok(price)
        }

        let header = self
            .provider
            .sealed_header_by_number_or_tag(BlockNumberOrTag::Latest)?
            .ok_or(EthApiError::HeaderNotFound(BlockId::latest()))?;

        // serialize concurrent computations, the tip cache itself is not used here
        let _guard = self.lowest_effective_tip_cache.lock().await;

        // another task may have computed the price for this head while we waited for the lock
        if let Some(price) = self.cached_price(header.hash()) {
            return Ok(price)
        }

        let mut suggestion = min_suggested_priority_fee;

        // find the maximum gas used by any of the transactions in the block to use as the
        // capacity margin for the block, if no receipts are found return the
        // suggested_min_priority_fee
        let receipts = self
            .cache
            .get_receipts(header.hash())
            .await?
            .ok_or(EthApiError::ReceiptsNotFound(BlockId::latest()))?;

        let mut max_tx_gas_used = 0u64;
        let mut last_cumulative_gas = 0;
        for receipt in receipts.as_ref() {
            let cumulative_gas = receipt.cumulative_gas_used();
            // get the gas used by each transaction in the block, by subtracting the
            // cumulative gas used of the previous transaction from the cumulative gas used of
            // the current transaction. This is because there is no gas_used()
            // method on the Receipt trait.
            let gas_used = cumulative_gas - last_cumulative_gas;
            max_tx_gas_used = max_tx_gas_used.max(gas_used);
            last_cumulative_gas = cumulative_gas;
        }

        // if the block is at capacity, the suggestion must be increased
        if header.gas_used() + max_tx_gas_used > header.gas_limit() {
            let Some(median_tip) = self.get_block_median_tip(header.hash()).await? else {
                return Ok(suggestion);
            };

            let new_suggestion = median_tip + median_tip / U256::from(10);

            if new_suggestion > suggestion {
                suggestion = new_suggestion;
            }
        }

        // constrain to the max price
        if let Some(max_price) = self.oracle_config.max_price &&
            suggestion > max_price
        {
            suggestion = max_price;
        }

        *self.last_price.write() =
            Some(GasPriceOracleResult { block_hash: header.hash(), price: suggestion });

        Ok(suggestion)
    }

    /// Get the median tip value for the given block. This is useful for determining
    /// tips when a block is at capacity.
    ///
    /// If the block cannot be found or has no transactions, this will return `None`.
    pub async fn get_block_median_tip(&self, block_hash: B256) -> EthResult<Option<U256>> {
        // check the cache (this will hit the disk if the block is not cached)
        let Some(block) = self.cache.get_recovered_block(block_hash).await? else {
            return Ok(None)
        };

        let base_fee_per_gas = block.base_fee_per_gas();

        // Filter, sort and collect the prices
        let prices = block
            .transactions_recovered()
            .filter_map(|tx| {
                if let Some(base_fee) = base_fee_per_gas {
                    (*tx).effective_tip_per_gas(base_fee)
                } else {
                    Some((*tx).priority_fee_or_price())
                }
            })
            .sorted()
            .collect::<Vec<_>>();

        let median = if prices.is_empty() {
            // if there are no prices, return `None`
            None
        } else if prices.len() % 2 == 1 {
            Some(U256::from(prices[prices.len() / 2]))
        } else {
            Some(U256::from((prices[prices.len() / 2 - 1] + prices[prices.len() / 2]) / 2))
        };

        Ok(median)
    }

    /// Returns the cached price if it was calculated for the given head.
    fn cached_price(&self, head_hash: B256) -> Option<U256> {
        let last_price = self.last_price.read();
        last_price.as_ref().filter(|last| last.block_hash == head_hash).map(|last| last.price)
    }
}

/// Samples the lowest eligible tips, preserving duplicate prices.
fn sample_block_tips(
    block: &RecoveredBlock<impl Block>,
    ignore_price: Option<u128>,
) -> Result<Vec<U256>, RpcInvalidTransactionError> {
    let base_fee_per_gas = block.base_fee_per_gas();
    let beneficiary = block.beneficiary();
    block
        .transactions_recovered()
        .filter(|tx| tx.signer() != beneficiary)
        .map(|tx| {
            if let Some(base_fee) = base_fee_per_gas {
                tx.effective_tip_per_gas(base_fee)
            } else {
                Some(tx.priority_fee_or_price())
            }
        })
        // An invalid fee cap (`None`) sorts below any configured threshold.
        .filter(|tip| *tip >= ignore_price)
        .k_smallest(SAMPLE_NUMBER)
        .map(|tip| tip.map(U256::from))
        .collect::<Option<_>>()
        .ok_or(RpcInvalidTransactionError::FeeCapTooLow)
}

/// Wrapper struct for `LruMap`
#[derive(Deref, DerefMut)]
pub struct EffectiveTipLruCache(LruMap<B256, (B256, Vec<U256>), FbBuildHasher<32>>);

impl Debug for EffectiveTipLruCache {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.debug_struct("EffectiveTipLruCache")
            .field("cache_length", &self.len())
            .field("cache_memory_usage", &self.memory_usage())
            .finish()
    }
}

/// Stores the last result that the oracle returned
#[derive(Debug, Clone)]
pub struct GasPriceOracleResult {
    /// The block hash that the oracle used to calculate the price
    pub block_hash: B256,
    /// The price that the oracle calculated
    pub price: U256,
}

impl Default for GasPriceOracleResult {
    fn default() -> Self {
        Self { block_hash: B256::ZERO, price: U256::from(GWEI_TO_WEI) }
    }
}

/// The wrapper type for gas limit
#[derive(Debug, Clone, Copy, From, Into)]
pub struct GasCap(pub u64);

impl Default for GasCap {
    fn default() -> Self {
        RPC_DEFAULT_GAS_CAP
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EthStateCacheConfig;
    use alloy_consensus::{Header, TxLegacy};
    use alloy_primitives::{Address, Signature};
    use reth_concurrency::_async::time::timeout;
    use reth_ethereum_primitives::{Block, BlockBody, EthPrimitives, TransactionSigned};
    use reth_storage_api::noop::NoopProvider;
    use reth_tasks::Runtime;
    use std::time::Duration;

    fn test_oracle() -> GasPriceOracle<NoopProvider> {
        let cache = EthStateCache::<EthPrimitives>::spawn_with(
            NoopProvider::default(),
            EthStateCacheConfig::default(),
            Runtime::test(),
        );
        GasPriceOracle::new(NoopProvider::default(), GasPriceOracleConfig::default(), cache)
    }

    #[reth_concurrency::test]
    async fn cached_price_for_head_does_not_wait_for_lock() {
        let oracle = test_oracle();

        // `NoopProvider` reports the zero hash as its head and has no headers, so only the cached
        // price can answer.
        let price = U256::from(42);
        *oracle.last_price.write() = Some(GasPriceOracleResult { block_hash: B256::ZERO, price });

        // a computation in flight holds the async mutex
        let _guard = oracle.lowest_effective_tip_cache.lock().await;

        let suggested = timeout(Duration::from_secs(1), oracle.suggest_tip_cap()).await;
        assert_eq!(suggested.unwrap().unwrap(), price);

        let suggested =
            timeout(Duration::from_secs(1), oracle.op_suggest_tip_cap(U256::ZERO)).await;
        assert_eq!(suggested.unwrap().unwrap(), price);
    }

    #[reth_concurrency::test]
    async fn stale_price_requires_latest_header() {
        let oracle = test_oracle();

        *oracle.last_price.write() = Some(GasPriceOracleResult {
            block_hash: B256::with_last_byte(1),
            price: U256::from(42),
        });

        let err = oracle.suggest_tip_cap().await.unwrap_err();
        assert!(
            matches!(&err, EthApiError::HeaderNotFound(id) if *id == BlockId::latest()),
            "{err:?}"
        );
    }

    fn block_with_gas_prices(
        base_fee_per_gas: Option<u64>,
        txs: &[(Address, u128)],
    ) -> RecoveredBlock<Block> {
        let (senders, transactions) = txs
            .iter()
            .map(|&(sender, gas_price)| {
                let tx = TxLegacy { gas_price, ..Default::default() };
                (sender, TransactionSigned::new_unhashed(tx.into(), Signature::test_signature()))
            })
            .unzip();
        RecoveredBlock::new_unhashed(
            Block {
                header: Header {
                    beneficiary: Address::ZERO,
                    base_fee_per_gas,
                    ..Default::default()
                },
                body: BlockBody { transactions, ..Default::default() },
            },
            senders,
        )
    }

    #[reth_concurrency::test]
    fn samples_lowest_eligible_tips_with_duplicates() {
        let sender = Address::with_last_byte(1);
        let txs = [
            (sender, 19),
            (sender, 16),
            (sender, 17),
            (Address::ZERO, 12),
            (sender, 11),
            (sender, 15),
            (sender, 12),
            (sender, 15),
        ];
        let block = block_with_gas_prices(Some(10), &txs);
        assert_eq!(sample_block_tips(&block, Some(2)).unwrap(), [2, 5, 5].map(U256::from));
    }

    #[reth_concurrency::test]
    fn samples_gas_prices_before_london() {
        let sender = Address::with_last_byte(1);
        let block = block_with_gas_prices(None, &[(sender, 12), (sender, 7)]);
        assert_eq!(sample_block_tips(&block, None).unwrap(), [7, 12].map(U256::from));
    }

    #[reth_concurrency::test]
    fn fee_cap_below_base_fee_only_errors_for_eligible_transactions() {
        let sender = Address::with_last_byte(1);
        let mut txs = [(sender, 13), (sender, 12), (sender, 11), (sender, 9)];
        let block = block_with_gas_prices(Some(10), &txs);
        let err = sample_block_tips(&block, None).unwrap_err();
        assert!(matches!(err, RpcInvalidTransactionError::FeeCapTooLow), "{err:?}");

        let expected = [1, 2, 3].map(U256::from);
        assert_eq!(sample_block_tips(&block, Some(0)).unwrap(), expected);

        txs[3].0 = Address::ZERO;
        let block = block_with_gas_prices(Some(10), &txs);
        assert_eq!(sample_block_tips(&block, None).unwrap(), expected);
    }
}
