use reth_concurrency::sync::thread;
use std::{cmp::max, time::Duration};

/// The default port for the http server
pub const DEFAULT_HTTP_RPC_PORT: u16 = 8545;

/// The default port for the ws server
pub const DEFAULT_WS_RPC_PORT: u16 = 8546;

/// The default port for the auth server.
pub const DEFAULT_AUTH_PORT: u16 = 8551;

/// The default maximum block range allowed to filter
pub const DEFAULT_MAX_BLOCKS_PER_FILTER: u64 = 100_000;

/// The default maximum number of filters that can be installed at the same time.
pub const DEFAULT_MAX_ACTIVE_FILTERS: usize = 10_000;

/// The default maximum number of addresses or alternatives in one log-filter topic position.
pub const DEFAULT_MAX_LOG_FILTER_VALUES: usize = 1_000;

/// The default maximum of logs in a single response.
pub const DEFAULT_MAX_LOGS_PER_RESPONSE: usize = 20_000;

/// The default maximum number of blocks for `trace_filter` requests.
pub const DEFAULT_MAX_TRACE_FILTER_BLOCKS: u64 = 100;

/// Setting for how many concurrent (heavier) _blocking_ IO requests are allowed.
///
/// What is considered a blocking IO request can depend on the RPC method. In general anything that
/// requires IO is considered blocking and should be spawned as blocking. This setting is however,
/// primarily intended for heavier blocking requests that require evm execution for example,
/// `eth_call` and alike. This is intended to be used with a semaphore that must be acquired before
/// a new task is spawned to avoid unnecessary pooling if the number of inflight requests exceeds
/// the available threads in the pool.
///
/// tokio's blocking pool, has a default of 512 and could grow unbounded, since requests like
/// `eth_call` also require a lot of cpu which will occupy the thread, we can set this to a lower
/// value.
pub const DEFAULT_MAX_BLOCKING_IO_REQUEST: usize = 256;

/// The default maximum number tracing requests we're allowing concurrently.
/// Tracing is mostly CPU bound so we're limiting the number of concurrent requests to something
/// lower that the number of cores, in order to minimize the impact on the rest of the system.
pub fn default_max_tracing_requests() -> usize {
    // We reserve 2 cores for the rest of the system
    const RESERVED: usize = 2;

    thread::available_parallelism()
        .map_or(25, |cpus| max(cpus.get().saturating_sub(RESERVED), RESERVED))
}

/// The default number of getproof calls we are allowing to run concurrently.
pub const DEFAULT_PROOF_PERMITS: usize = 25;

/// The default IPC endpoint
pub const DEFAULT_IPC_ENDPOINT: &str = "/tmp/reth.ipc";

/// The `engine_api` IPC endpoint
pub const DEFAULT_ENGINE_API_IPC_ENDPOINT: &str = "/tmp/reth_engine_api.ipc";

/// The default limit for blocks count in `eth_simulateV1`.
pub const DEFAULT_MAX_SIMULATE_BLOCKS: u64 = 256;

/// The default maximum number of calls in a single `eth_callMany`, `trace_callMany` or
/// `debug_traceCallMany` request.
pub const DEFAULT_MAX_CALL_MANY_CALLS: usize = 1024;

/// The default timeout of an `eth_callMany`, `trace_callMany` or `debug_traceCallMany` request,
/// matching geth's `eth_call` timeout. It starts with the request's first call, and no call
/// starts after it expires.
pub const DEFAULT_CALL_MANY_TIMEOUT: Duration = Duration::from_secs(5);

/// The default maximum number of total storage slots for `eth_getStorageValues`.
pub const DEFAULT_MAX_STORAGE_VALUES_SLOTS: usize = 1024;

/// The default maximum number of storage slots (and, for multi-proofs, targets) accepted by a
/// single `eth_getProof` or multi-proof request.
///
/// Bounds the work a request holds a proof permit for, since proof node selection scales with
/// the number of requested slots.
pub const DEFAULT_MAX_PROOF_SLOTS: usize = 1024;

/// The default eth historical proof window.
pub const DEFAULT_ETH_PROOF_WINDOW: u64 = 0;

/// The default eth tx fee cap is 1 ETH
pub const DEFAULT_TX_FEE_CAP_WEI: u128 = 1_000_000_000_000_000_000u128;

/// Maximum eth historical proof window. Equivalent to roughly 6 months of data on a 12
/// second block time, and a month on a 2 second block time.
pub const MAX_ETH_PROOF_WINDOW: u64 = 28 * 24 * 60 * 60 / 2;

/// Default timeout for send raw transaction sync in seconds.
pub const RPC_DEFAULT_SEND_RAW_TX_SYNC_TIMEOUT_SECS: Duration = Duration::from_secs(30);

/// Maximum nesting depth of a `mev_simBundle` bundle, counting the top-level bundle as 1.
pub const MAX_SIM_BUNDLE_DEPTH: usize = 5;

/// Maximum number of items in a `mev_simBundle` bundle. RPC decoding counts the items of all
/// nested bodies together, and the handler checks each body on its own.
pub const MAX_SIM_BUNDLE_ITEMS: usize = 50;

/// GPO specific constants
pub mod gas_oracle {
    use alloy_primitives::U256;

    /// The number of transactions sampled in a block
    pub const SAMPLE_NUMBER: usize = 3_usize;

    /// The default maximum number of blocks to use for the gas price oracle.
    pub const MAX_HEADER_HISTORY: u64 = 1024;

    /// The default maximum number of allowed reward percentiles, and the fixed cap
    /// `eth_feeHistory` applies while decoding them.
    pub const MAX_REWARD_PERCENTILE_COUNT: u64 = 100;

    /// Number of recent blocks to check for gas price
    pub const DEFAULT_GAS_PRICE_BLOCKS: u32 = 20;

    /// The percentile of gas prices to use for the estimate
    pub const DEFAULT_GAS_PRICE_PERCENTILE: u32 = 60;

    /// Maximum transaction priority fee (or gas price before London Fork) to be recommended by the
    /// gas price oracle
    pub const DEFAULT_MAX_GAS_PRICE: U256 = U256::from_limbs([500_000_000_000u64, 0, 0, 0]);

    /// The default minimum gas price, under which the sample will be ignored
    pub const DEFAULT_IGNORE_GAS_PRICE: U256 = U256::from_limbs([2, 0, 0, 0]);

    /// The default gas limit for `eth_call` and adjacent calls.
    ///
    /// This is the geth default. It covers the 200M block gas limit of the Glamsterdam test
    /// networks, so a call can use the gas of a full block.
    pub const RPC_DEFAULT_GAS_CAP: u64 = 200_000_000;

    /// Allowed error ratio for gas estimation
    /// Taken from Geth's implementation in order to pass the hive tests
    /// <https://github.com/ethereum/go-ethereum/blob/a5a4fa7032bb248f5a7c40f4e8df2b131c4186a4/internal/ethapi/api.go#L56>
    pub const ESTIMATE_GAS_ERROR_RATIO: f64 = 0.015;

    /// Gas required at the beginning of a call.
    pub const CALL_STIPEND_GAS: u64 = 2_300;
}

/// Cache specific constants
pub mod cache {
    use std::time::Duration;

    /// Default estimated block payload limit: 2 GiB.
    pub const DEFAULT_BLOCK_CACHE_MAX_BYTES: usize = 2 * 1024 * 1024 * 1024;

    /// Default estimated receipts payload limit: 1 GiB.
    pub const DEFAULT_RECEIPT_CACHE_MAX_BYTES: usize = 1024 * 1024 * 1024;

    /// Default estimated block access list payload limit: 500 MiB.
    pub const DEFAULT_BAL_CACHE_MAX_BYTES: usize = 500 * 1024 * 1024;

    /// Default idle timeout for cached blocks, receipts, and block access lists.
    pub const DEFAULT_CACHE_IDLE_TIMEOUT: Duration = Duration::from_secs(60 * 60);

    /// Default cache size for the block cache: 1000 blocks.
    pub const DEFAULT_BLOCK_CACHE_MAX_LEN: u32 = 1000;

    /// Default cache size for the receipts cache: 500 blocks' receipts.
    pub const DEFAULT_RECEIPT_CACHE_MAX_LEN: u32 = 500;

    /// Default cache size for the EVM BAL cache: 1000 block access lists.
    pub const DEFAULT_BAL_CACHE_MAX_LEN: u32 = 1000;

    /// Default number of concurrent database requests.
    pub const DEFAULT_CONCURRENT_DB_REQUESTS: usize = 512;

    /// Default maximum number of transaction hashes to cache for lookups.
    pub const DEFAULT_MAX_CACHED_TX_HASHES: u32 = 100_000;
}
