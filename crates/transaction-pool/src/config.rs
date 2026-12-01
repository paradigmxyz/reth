use crate::{
    maintain::MAX_QUEUED_TRANSACTION_LIFETIME,
    pool::{NEW_TX_LISTENER_BUFFER_SIZE, PENDING_TX_LISTENER_BUFFER_SIZE},
    PoolSize, TransactionOrigin,
};
use alloy_consensus::{constants::EIP4844_TX_TYPE_ID, Transaction};
use alloy_eips::eip1559::{ETHEREUM_BLOCK_GAS_LIMIT_30M, MIN_PROTOCOL_BASE_FEE};
use alloy_primitives::{map::AddressSet, Address};
use std::{ops::Mul, time::Duration};

/// Guarantees max transactions for one sender, compatible with geth/erigon
pub const TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER: usize = 16;

/// Max transactions for one local sender, unless `max_account_slots` is higher.
///
/// Local senders are exempt from `max_account_slots`, but are still capped because every insert
/// walks all pooled transactions of the sender. The transaction at the sender's on-chain nonce is
/// always admitted and not counted, so a sender can hold one more transaction than this cap.
pub const TXPOOL_MAX_LOCAL_ACCOUNT_SLOTS_PER_SENDER: usize = 1_000;

/// The default maximum allowed number of transactions in the given subpool.
pub const TXPOOL_SUBPOOL_MAX_TXS_DEFAULT: usize = 10_000;

/// The default maximum allowed size of the given subpool.
pub const TXPOOL_SUBPOOL_MAX_SIZE_MB_DEFAULT: usize = 20;

/// The default additional validation tasks size.
pub const DEFAULT_TXPOOL_ADDITIONAL_VALIDATION_TASKS: usize = 1;

/// Default price bump (in %) for the transaction pool underpriced check.
pub const DEFAULT_PRICE_BUMP: u128 = 10;

/// Replace blob price bump (in %) for the transaction pool underpriced check.
///
/// This enforces that a blob transaction requires a 100% price bump to be replaced
pub const REPLACE_BLOB_PRICE_BUMP: u128 = 100;

/// Default maximum new transactions for broadcasting.
pub const MAX_NEW_PENDING_TXS_NOTIFICATIONS: usize = 200;

/// Default maximum allowed in flight delegated transactions per account.
pub const DEFAULT_MAX_INFLIGHT_DELEGATED_SLOTS: usize = 1;

/// Configuration options for the Transaction pool.
#[derive(Debug, Clone)]
pub struct PoolConfig {
    /// Max number of transactions in the pending sub-pool
    pub pending_limit: SubPoolLimit,
    /// Max number of transactions in the basefee sub-pool
    pub basefee_limit: SubPoolLimit,
    /// Max number of transactions in the queued sub-pool
    pub queued_limit: SubPoolLimit,
    /// Max number of transactions in the blob sub-pool
    pub blob_limit: SubPoolLimit,
    /// Blob cache size
    pub blob_cache_size: Option<u32>,
    /// Max number of executable transaction slots guaranteed per account
    pub max_account_slots: usize,
    /// Price bump (in %) for the transaction pool underpriced check.
    pub price_bumps: PriceBumpConfig,
    /// Minimum base fee required by the protocol.
    pub minimal_protocol_basefee: u64,
    /// Minimum priority fee required for transaction acceptance into the pool.
    pub minimum_priority_fee: Option<u128>,
    /// The max gas limit for transactions in the pool
    pub gas_limit: u64,
    /// How to handle locally received transactions:
    /// [`TransactionOrigin::Local`](TransactionOrigin).
    pub local_transactions_config: LocalTransactionConfig,
    /// Bound on number of pending transactions from `reth_network::TransactionsManager` to buffer.
    pub pending_tx_listener_buffer_size: usize,
    /// Bound on number of new transactions from `reth_network::TransactionsManager` to buffer.
    pub new_tx_listener_buffer_size: usize,
    /// How many new pending transactions to buffer and send iterators in progress.
    pub max_new_pending_txs_notifications: usize,
    /// Maximum lifetime for transactions in the pool
    pub max_queued_lifetime: Duration,
    /// The maximum allowed inflight transactions a delegated sender can have.
    ///
    /// This restricts how many executable transaction a delegated sender can stack.
    pub max_inflight_delegated_slot_limit: usize,
    /// Whether to enforce the sender nonce tracked from canonical updates over the nonce a
    /// transaction was validated against, rejecting transactions below it.
    ///
    /// Closes the window in which a validation result that predates a block inserts an already
    /// mined nonce as pending. Assumes sender nonces only move forward, so this is primarily
    /// recommended for chains without reorgs and very low block times. Disabled by default.
    pub enforce_tracked_nonce: bool,
}

impl PoolConfig {
    /// Sets the minimal protocol base fee to 0, effectively disabling checks that enforce that a
    /// transaction's fee must be higher than the [`MIN_PROTOCOL_BASE_FEE`] which is the lowest
    /// value the ethereum EIP-1559 base fee can reach.
    pub const fn with_disabled_protocol_base_fee(self) -> Self {
        self.with_protocol_base_fee(0)
    }

    /// Configures the minimal protocol base fee that should be enforced.
    ///
    /// Ethereum's EIP-1559 base fee can't drop below [`MIN_PROTOCOL_BASE_FEE`] hence this is
    /// enforced by default in the pool.
    pub const fn with_protocol_base_fee(mut self, protocol_base_fee: u64) -> Self {
        self.minimal_protocol_basefee = protocol_base_fee;
        self
    }

    /// Configures how many slots are available for a delegated sender.
    pub const fn with_max_inflight_delegated_slots(
        mut self,
        max_inflight_delegation_limit: usize,
    ) -> Self {
        self.max_inflight_delegated_slot_limit = max_inflight_delegation_limit;
        self
    }

    /// Configures whether the sender nonce tracked from canonical updates is enforced on
    /// insertion, see [`Self::enforce_tracked_nonce`].
    pub const fn with_enforce_tracked_nonce(mut self, enforce: bool) -> Self {
        self.enforce_tracked_nonce = enforce;
        self
    }

    /// Returns whether the size and amount constraints in any sub-pools are exceeded.
    #[inline]
    pub const fn is_exceeded(&self, pool_size: PoolSize) -> bool {
        self.blob_limit.is_exceeded(pool_size.blob, pool_size.blob_size) ||
            self.pending_limit.is_exceeded(pool_size.pending, pool_size.pending_size) ||
            self.basefee_limit.is_exceeded(pool_size.basefee, pool_size.basefee_size) ||
            self.queued_limit.is_exceeded(pool_size.queued, pool_size.queued_size)
    }
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            pending_limit: Default::default(),
            basefee_limit: Default::default(),
            queued_limit: Default::default(),
            blob_limit: Default::default(),
            blob_cache_size: None,
            max_account_slots: TXPOOL_MAX_ACCOUNT_SLOTS_PER_SENDER,
            price_bumps: Default::default(),
            minimal_protocol_basefee: MIN_PROTOCOL_BASE_FEE,
            minimum_priority_fee: None,
            gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
            local_transactions_config: Default::default(),
            pending_tx_listener_buffer_size: PENDING_TX_LISTENER_BUFFER_SIZE,
            new_tx_listener_buffer_size: NEW_TX_LISTENER_BUFFER_SIZE,
            max_new_pending_txs_notifications: MAX_NEW_PENDING_TXS_NOTIFICATIONS,
            max_queued_lifetime: MAX_QUEUED_TRANSACTION_LIFETIME,
            max_inflight_delegated_slot_limit: DEFAULT_MAX_INFLIGHT_DELEGATED_SLOTS,
            enforce_tracked_nonce: false,
        }
    }
}

/// Size limits for a sub-pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubPoolLimit {
    /// Maximum amount of transaction in the pool.
    pub max_txs: usize,
    /// Maximum combined size (in bytes) of transactions in the pool.
    pub max_size: usize,
}

impl SubPoolLimit {
    /// Creates a new instance with the given limits.
    pub const fn new(max_txs: usize, max_size: usize) -> Self {
        Self { max_txs, max_size }
    }

    /// Creates an unlimited [`SubPoolLimit`]
    pub const fn max() -> Self {
        Self::new(usize::MAX, usize::MAX)
    }

    /// Returns whether the size or amount constraint is violated.
    #[inline]
    pub const fn is_exceeded(&self, txs: usize, size: usize) -> bool {
        self.max_txs < txs || self.max_size < size
    }

    /// Returns how many transactions exceed the configured limit.
    pub const fn tx_excess(&self, txs: usize) -> Option<usize> {
        txs.checked_sub(self.max_txs)
    }
}

impl Mul<usize> for SubPoolLimit {
    type Output = Self;

    fn mul(self, rhs: usize) -> Self::Output {
        let Self { max_txs, max_size } = self;
        Self { max_txs: max_txs * rhs, max_size: max_size * rhs }
    }
}

impl Default for SubPoolLimit {
    fn default() -> Self {
        // either 10k transactions or 20MB
        Self {
            max_txs: TXPOOL_SUBPOOL_MAX_TXS_DEFAULT,
            max_size: TXPOOL_SUBPOOL_MAX_SIZE_MB_DEFAULT * 1024 * 1024,
        }
    }
}

/// Price bump config (in %) for the transaction pool underpriced check.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub struct PriceBumpConfig {
    /// Default price bump (in %) for the transaction pool underpriced check.
    pub default_price_bump: u128,
    /// Replace blob price bump (in %) for the transaction pool underpriced check.
    pub replace_blob_tx_price_bump: u128,
}

impl PriceBumpConfig {
    /// Returns the price bump required to replace the given transaction type.
    #[inline]
    pub const fn price_bump(&self, tx_type: u8) -> u128 {
        if tx_type == EIP4844_TX_TYPE_ID {
            return self.replace_blob_tx_price_bump
        }
        self.default_price_bump
    }

    /// Determines whether a candidate transaction (`maybe_replacement`) is underpriced compared to
    /// an existing transaction in the pool.
    ///
    /// A transaction is considered underpriced if it doesn't meet the required fee bump threshold.
    /// This applies to both standard gas fees and, for blob-carrying transactions (EIP-4844),
    /// the blob-specific fees.
    #[inline]
    pub fn is_replacement_underpriced<T: Transaction + ?Sized>(
        &self,
        existing: &T,
        maybe_replacement: &T,
    ) -> bool {
        // Retrieve the required price bump percentage for this type of transaction.
        //
        // The bump is different for EIP-4844 and other transactions. See `PriceBumpConfig`.
        let price_bump = self.price_bump(existing.ty());
        let required_bumped_fee =
            |existing_fee: u128| existing_fee.saturating_mul(100 + price_bump).div_ceil(100);

        // Check if the max fee per gas is underpriced.
        if maybe_replacement.max_fee_per_gas() < required_bumped_fee(existing.max_fee_per_gas()) {
            return true
        }

        // Check if the priority fee is underpriced. Legacy and EIP-2930 transactions have no
        // separate priority fee, so their gas price counts as the tip.
        if maybe_replacement.priority_fee_or_price() <
            required_bumped_fee(existing.priority_fee_or_price())
        {
            return true
        }

        // Check max blob fee per gas
        if let Some(existing_max_blob_fee_per_gas) = existing.max_fee_per_blob_gas() {
            // This enforces that blob txs can only be replaced by blob txs
            let replacement_max_blob_fee_per_gas =
                maybe_replacement.max_fee_per_blob_gas().unwrap_or_default();
            if replacement_max_blob_fee_per_gas < required_bumped_fee(existing_max_blob_fee_per_gas)
            {
                return true
            }
        }

        false
    }
}

impl Default for PriceBumpConfig {
    fn default() -> Self {
        Self {
            default_price_bump: DEFAULT_PRICE_BUMP,
            replace_blob_tx_price_bump: REPLACE_BLOB_PRICE_BUMP,
        }
    }
}

/// Configuration options for the locally received transactions:
/// [`TransactionOrigin::Local`](TransactionOrigin)
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct LocalTransactionConfig {
    /// Apply no exemptions to the locally received transactions.
    ///
    /// This includes:
    ///   - available slots are limited to the configured `max_account_slots` of [`PoolConfig`]
    ///     instead of [`TXPOOL_MAX_LOCAL_ACCOUNT_SLOTS_PER_SENDER`]
    ///   - no price exemptions
    ///   - no eviction exemptions
    pub no_exemptions: bool,
    /// Addresses that will be considered as local. Above exemptions apply.
    pub local_addresses: AddressSet,
    /// Flag indicating whether local transactions should be propagated.
    pub propagate_local_transactions: bool,
}

impl Default for LocalTransactionConfig {
    fn default() -> Self {
        Self {
            no_exemptions: false,
            local_addresses: AddressSet::default(),
            propagate_local_transactions: true,
        }
    }
}

impl LocalTransactionConfig {
    /// Returns whether local transactions are not exempt from the configured limits.
    #[inline]
    pub const fn no_local_exemptions(&self) -> bool {
        self.no_exemptions
    }

    /// Returns whether the local addresses vector contains the given address.
    #[inline]
    pub fn contains_local_address(&self, address: &Address) -> bool {
        self.local_addresses.contains(address)
    }

    /// Returns whether the particular transaction should be considered local.
    ///
    /// This always returns false if the local exemptions are disabled.
    #[inline]
    pub fn is_local(&self, origin: TransactionOrigin, sender: &Address) -> bool {
        if self.no_local_exemptions() {
            return false
        }
        origin.is_local() || self.contains_local_address(sender)
    }

    /// Sets toggle to propagate transactions received locally by this client (e.g
    /// transactions from `eth_sendTransaction` to this nodes' RPC server)
    ///
    /// If set to false, only transactions received by network peers (via
    /// p2p) will be marked as propagated in the local transaction pool and returned on a
    /// `GetPooledTransactions` p2p request
    pub const fn set_propagate_local_transactions(mut self, propagate_local_txs: bool) -> Self {
        self.propagate_local_transactions = propagate_local_txs;
        self
    }
}

#[cfg(test)]
mod tests {
    use alloy_consensus::{TxEip1559, TxEip4844, TxLegacy, TypedTransaction};

    use super::*;

    #[test]
    fn replacement_uses_configured_price_bump() {
        let config = PriceBumpConfig { default_price_bump: 25, ..Default::default() };
        let existing =
            TxEip1559 { max_fee_per_gas: 100, max_priority_fee_per_gas: 10, ..Default::default() };
        let mut replacement = existing.clone();
        replacement.max_fee_per_gas = 125;
        replacement.max_priority_fee_per_gas = 12;
        assert!(config.is_replacement_underpriced(&existing, &replacement));

        replacement.max_priority_fee_per_gas = 13;
        assert!(!config.is_replacement_underpriced(&existing, &replacement));

        replacement.max_fee_per_gas = 124;
        assert!(config.is_replacement_underpriced(&existing, &replacement));
    }

    #[test]
    fn blob_replacement_requires_all_fee_bumps() {
        let config = PriceBumpConfig::default();
        let existing = TxEip4844 {
            max_fee_per_gas: 100,
            max_priority_fee_per_gas: 10,
            max_fee_per_blob_gas: 50,
            ..Default::default()
        };
        let replacement = TxEip4844 {
            max_fee_per_gas: 200,
            max_priority_fee_per_gas: 20,
            max_fee_per_blob_gas: 100,
            ..existing.clone()
        };
        assert!(!config.is_replacement_underpriced(&existing, &replacement));

        let mut underpriced = replacement.clone();
        underpriced.max_fee_per_gas -= 1;
        assert!(config.is_replacement_underpriced(&existing, &underpriced));

        let mut underpriced = replacement.clone();
        underpriced.max_priority_fee_per_gas -= 1;
        assert!(config.is_replacement_underpriced(&existing, &underpriced));

        let mut underpriced = replacement;
        underpriced.max_fee_per_blob_gas -= 1;
        assert!(config.is_replacement_underpriced(&existing, &underpriced));
    }

    #[test]
    fn zero_tip_replacement_requires_priority_fee_bump() {
        let config = PriceBumpConfig::default();
        let existing =
            TxEip1559 { max_fee_per_gas: 100, max_priority_fee_per_gas: 90, ..Default::default() };
        let replacement =
            TxEip1559 { max_fee_per_gas: 110, max_priority_fee_per_gas: 0, ..Default::default() };
        assert!(config.is_replacement_underpriced(&existing, &replacement));

        let existing = TxEip1559 { max_fee_per_gas: 100, ..Default::default() };
        let replacement = TxEip1559 { max_fee_per_gas: 110, ..Default::default() };
        assert!(!config.is_replacement_underpriced(&existing, &replacement));
    }

    #[test]
    fn legacy_gas_price_counts_as_priority_fee() {
        let config = PriceBumpConfig::default();
        let existing = TypedTransaction::Legacy(TxLegacy { gas_price: 100, ..Default::default() });
        let replacement = |max_priority_fee_per_gas| {
            TypedTransaction::Eip1559(TxEip1559 {
                max_fee_per_gas: 110,
                max_priority_fee_per_gas,
                ..Default::default()
            })
        };
        assert!(config.is_replacement_underpriced(&existing, &replacement(109)));
        assert!(!config.is_replacement_underpriced(&existing, &replacement(110)));
    }

    #[test]
    fn test_pool_size_sanity() {
        let pool_size = PoolSize {
            pending: 0,
            pending_size: 0,
            basefee: 0,
            basefee_size: 0,
            queued: 0,
            queued_size: 0,
            blob: 0,
            blob_size: 0,
            ..Default::default()
        };

        // the current size is zero so this should not exceed any limits
        let config = PoolConfig::default();
        assert!(!config.is_exceeded(pool_size));

        // set them to be above the limits
        let pool_size = PoolSize {
            pending: config.pending_limit.max_txs + 1,
            pending_size: config.pending_limit.max_size + 1,
            basefee: config.basefee_limit.max_txs + 1,
            basefee_size: config.basefee_limit.max_size + 1,
            queued: config.queued_limit.max_txs + 1,
            queued_size: config.queued_limit.max_size + 1,
            blob: config.blob_limit.max_txs + 1,
            blob_size: config.blob_limit.max_size + 1,
            ..Default::default()
        };

        // now this should be above the limits
        assert!(config.is_exceeded(pool_size));
    }

    #[test]
    fn test_default_config() {
        let config = LocalTransactionConfig::default();

        assert!(!config.no_exemptions);
        assert!(config.local_addresses.is_empty());
        assert!(config.propagate_local_transactions);
    }

    #[test]
    fn test_no_local_exemptions() {
        let config = LocalTransactionConfig { no_exemptions: true, ..Default::default() };
        assert!(config.no_local_exemptions());
    }

    #[test]
    fn test_contains_local_address() {
        let address = Address::repeat_byte(1);
        let mut local_addresses = AddressSet::default();
        local_addresses.insert(address);

        let config = LocalTransactionConfig { local_addresses, ..Default::default() };

        // Should contain the inserted address
        assert!(config.contains_local_address(&address));

        // Should not contain another random address
        assert!(!config.contains_local_address(&Address::repeat_byte(2)));
    }

    #[test]
    fn test_is_local_with_no_exemptions() {
        let address = Address::repeat_byte(1);
        let config = LocalTransactionConfig {
            no_exemptions: true,
            local_addresses: AddressSet::default(),
            ..Default::default()
        };

        // Should return false as no exemptions is set to true
        assert!(!config.is_local(TransactionOrigin::Local, &address));
    }

    #[test]
    fn test_is_local_without_no_exemptions() {
        let address = Address::repeat_byte(1);
        let mut local_addresses = AddressSet::default();
        local_addresses.insert(address);

        let config =
            LocalTransactionConfig { no_exemptions: false, local_addresses, ..Default::default() };

        // Should return true as the transaction origin is local
        assert!(config.is_local(TransactionOrigin::Local, &Address::repeat_byte(2)));
        assert!(config.is_local(TransactionOrigin::Local, &address));

        // Should return true as the address is in the local_addresses set
        assert!(config.is_local(TransactionOrigin::External, &address));
        // Should return false as the address is not in the local_addresses set
        assert!(!config.is_local(TransactionOrigin::External, &Address::repeat_byte(2)));
    }

    #[test]
    fn test_set_propagate_local_transactions() {
        let config = LocalTransactionConfig::default();
        assert!(config.propagate_local_transactions);

        let new_config = config.set_propagate_local_transactions(false);
        assert!(!new_config.propagate_local_transactions);
    }

    #[test]
    fn scale_pool_limit() {
        let limit = SubPoolLimit::default();
        let double = limit * 2;
        assert_eq!(
            double,
            SubPoolLimit { max_txs: limit.max_txs * 2, max_size: limit.max_size * 2 }
        )
    }
}
