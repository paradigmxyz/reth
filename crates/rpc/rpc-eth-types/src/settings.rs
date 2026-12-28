//! Settings for initializing and serving the `eth` RPC API.

use crate::{builder::config::PendingBlockKind, RPC_DEFAULT_GAS_CAP};
use reth_evm::SenderRecoveryCache;
use reth_rpc_server_types::constants::{
    DEFAULT_ETH_PROOF_WINDOW, DEFAULT_MAX_BLOCKING_IO_REQUEST, DEFAULT_MAX_SIMULATE_BLOCKS,
    DEFAULT_PROOF_PERMITS, RPC_DEFAULT_SEND_RAW_TX_SYNC_TIMEOUT_SECS,
};
use reth_transaction_pool::BatchTxLimits;
use std::time::Duration;

/// Settings used when initializing the API and serving `eth` RPC requests.
///
/// These settings are shared by the API's helper traits so additional settings can be exposed
/// without adding individual trait methods. Concurrency and batching limits take effect when the
/// API is constructed.
#[derive(Debug, Clone)]
pub struct EthApiSettings {
    /// Cache of recovered transaction senders shared with transaction ingress and execution.
    pub sender_recovery_cache: Option<SenderRecoveryCache>,
    /// Maximum number of concurrent proof requests.
    pub proof_permits: usize,
    /// Maximum batch size for transaction insertions.
    pub max_batch_size: usize,
    /// Aggregate count and retained-byte limits for queued and processing RPC transactions.
    pub tx_admission_limits: BatchTxLimits,
    /// Maximum number of concurrent blocking IO requests.
    pub max_blocking_io_requests: usize,
    /// Cache computed block access lists for transaction tracing. Traces of blocks before Cancun
    /// do not use them.
    pub cache_computed_bals: bool,
    /// Maximum gas limit for `eth_call`, `eth_estimateGas`, and call tracing RPC methods.
    pub gas_cap: u64,
    /// Maximum number of blocks for `eth_simulateV1`.
    pub max_simulate_blocks: u64,
    /// Maximum bytes a single traced transaction may record. `None` is unlimited.
    pub max_trace_bytes: Option<usize>,
    /// The RPC server's response size limit in bytes, which bounds the struct logs of a debug
    /// trace response. `None` is unlimited.
    pub max_response_size: Option<usize>,
    /// Whether to compute state roots for `eth_simulateV1`.
    pub compute_state_root_for_eth_simulate: bool,
    /// Maximum number of blocks into the past for generating state proofs.
    pub eth_proof_window: u64,
    /// Configuration for pending block construction.
    pub pending_block_kind: PendingBlockKind,
    /// Timeout duration for `send_raw_transaction_sync` RPC method.
    pub send_raw_transaction_sync_timeout: Duration,
    /// Maximum memory the EVM can allocate per call frame in an RPC request.
    pub evm_memory_limit: u64,
    /// Whether to force upcasting EIP-4844 blob sidecars to EIP-7594 format when Osaka is active.
    pub force_blob_sidecar_upcasting: bool,
}

impl Default for EthApiSettings {
    fn default() -> Self {
        Self {
            sender_recovery_cache: None,
            proof_permits: DEFAULT_PROOF_PERMITS,
            max_batch_size: 1,
            tx_admission_limits: BatchTxLimits::default(),
            max_blocking_io_requests: DEFAULT_MAX_BLOCKING_IO_REQUEST,
            cache_computed_bals: false,
            gas_cap: RPC_DEFAULT_GAS_CAP.into(),
            max_simulate_blocks: DEFAULT_MAX_SIMULATE_BLOCKS,
            max_trace_bytes: None,
            max_response_size: None,
            compute_state_root_for_eth_simulate: false,
            eth_proof_window: DEFAULT_ETH_PROOF_WINDOW,
            pending_block_kind: PendingBlockKind::default(),
            send_raw_transaction_sync_timeout: RPC_DEFAULT_SEND_RAW_TX_SYNC_TIMEOUT_SECS,
            evm_memory_limit: 100 * 1024 * 1024,
            force_blob_sidecar_upcasting: false,
        }
    }
}
