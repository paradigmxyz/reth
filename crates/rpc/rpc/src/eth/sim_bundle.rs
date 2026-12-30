//! `Eth` Sim bundle implementation and helpers.

use crate::eth::bundle::BundleBlockGas;
use alloy_consensus::{transaction::TxHashRef, BlockHeader};
use alloy_primitives::{Bytes, U256};
use alloy_rpc_types_eth::{BlockId, Log};
use alloy_rpc_types_mev::{
    BundleItem, Inclusion, MevSendBundle, SimBundleLogs, SimBundleOverrides, SimBundleResponse,
};
use evm2::evm::DynDatabase;
use jsonrpsee::core::RpcResult;
use reth_evm::{ConfigureEvm, Evm, EvmEnv};
use reth_rpc_api::{BoundedMevSendBundle, MevSimApiServer};
use reth_rpc_eth_api::{
    helpers::{block::LoadBlock, Call, EthTransactions},
    FromEthApiError, FromEvmError,
};
use reth_rpc_eth_types::{
    cache::db::apply_block_overrides, EthApiError, RpcInvalidTransactionError,
};
use reth_rpc_server_types::constants::{MAX_SIM_BUNDLE_DEPTH, MAX_SIM_BUNDLE_ITEMS};
use reth_tasks::{cancel::is_cancelled, pool::BlockingTaskGuard};
use reth_transaction_pool::{PoolTransaction, TransactionPool};
use std::{sync::Arc, time::Duration};
use tracing::trace;

/// Default simulation timeout
pub(crate) const DEFAULT_SIM_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum simulation timeout
pub(crate) const MAX_SIM_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum payout cost
const SBUNDLE_PAYOUT_MAX_COST: u64 = 30_000;

/// A flattened representation of a bundle item containing transaction and associated metadata.
#[derive(Clone, Debug)]
pub struct FlattenedBundleItem {
    /// The raw signed transaction, decoded and recovered when the simulation reaches it
    pub tx: Bytes,
    /// Whether the transaction is allowed to revert
    pub can_revert: bool,
    /// Item-level inclusion constraints
    pub inclusion: Inclusion,
    /// Optional refund percent for the bundle item
    pub refund_percent: Option<u64>,
    /// Number of refund payouts for the bundle item, used when `refund_percent` is set.
    ///
    /// Without refund configs the refund is a single payout to the transaction signer.
    pub refund_payouts: usize,
}

/// `Eth` sim bundle implementation.
pub struct EthSimBundle<Eth> {
    /// All nested fields bundled together.
    inner: Arc<EthSimBundleInner<Eth>>,
}

impl<Eth> EthSimBundle<Eth> {
    /// Create a new `EthSimBundle` instance.
    pub fn new(eth_api: Eth, blocking_task_guard: BlockingTaskGuard) -> Self {
        Self { inner: Arc::new(EthSimBundleInner { eth_api, blocking_task_guard }) }
    }

    /// Access the underlying `Eth` API.
    pub fn eth_api(&self) -> &Eth {
        &self.inner.eth_api
    }

    /// Builds a hierarchical `SimBundleLogs` structure from flattened transaction logs.
    fn build_bundle_logs(
        bundle: &MevSendBundle,
        flat_logs: &[Vec<Log>],
    ) -> Result<Vec<SimBundleLogs>, EthApiError> {
        struct BundleFrame<'a> {
            bundle: &'a MevSendBundle,
            next_idx: usize,
            logs: Vec<SimBundleLogs>,
        }

        let mut stack = vec![BundleFrame { bundle, next_idx: 0, logs: Vec::new() }];
        let mut flat_log_idx = 0;
        let mut root_logs = None;

        while let Some(mut frame) = stack.pop() {
            if frame.next_idx == frame.bundle.bundle_body.len() {
                if let Some(parent) = stack.last_mut() {
                    parent
                        .logs
                        .push(SimBundleLogs { tx_logs: None, bundle_logs: Some(frame.logs) });
                } else {
                    root_logs = Some(frame.logs);
                }

                continue;
            }

            match &frame.bundle.bundle_body[frame.next_idx] {
                BundleItem::Tx { .. } => {
                    let tx_logs = flat_logs.get(flat_log_idx).cloned().ok_or_else(|| {
                        EthApiError::InvalidParams(EthSimBundleError::UnmatchedBundle.to_string())
                    })?;

                    frame.logs.push(SimBundleLogs { tx_logs: Some(tx_logs), bundle_logs: None });
                    frame.next_idx += 1;
                    flat_log_idx += 1;
                    stack.push(frame);
                }
                BundleItem::Bundle { bundle } => {
                    frame.next_idx += 1;
                    stack.push(frame);
                    stack.push(BundleFrame { bundle, next_idx: 0, logs: Vec::new() });
                }
                BundleItem::Hash { .. } => {
                    return Err(EthApiError::InvalidParams(
                        EthSimBundleError::InvalidBundle.to_string(),
                    ));
                }
            }
        }

        if flat_log_idx != flat_logs.len() {
            return Err(EthApiError::InvalidParams(EthSimBundleError::UnmatchedBundle.to_string()));
        }

        root_logs.ok_or_else(|| {
            EthApiError::InvalidParams(EthSimBundleError::UnmatchedBundle.to_string())
        })
    }
}

impl<Eth> EthSimBundle<Eth>
where
    Eth: EthTransactions + LoadBlock + Call,
{
    /// Flattens a potentially nested bundle into a list of individual transactions in a
    /// `FlattenedBundleItem` with their associated metadata. This handles recursive bundle
    /// processing up to `MAX_SIM_BUNDLE_DEPTH` and `MAX_SIM_BUNDLE_ITEMS`, preserving
    /// inclusion and refund settings from parent bundles. The transactions are not decoded here.
    fn parse_and_flatten_bundle(
        &self,
        request: &MevSendBundle,
    ) -> Result<Vec<FlattenedBundleItem>, EthApiError> {
        let mut items = Vec::new();

        // Stack for processing bundles
        let mut stack = Vec::new();

        // Start with initial bundle, index 0, and depth 1
        stack.push((request, 0, 1));

        while let Some((current_bundle, mut idx, depth)) = stack.pop() {
            // Check max depth
            if depth > MAX_SIM_BUNDLE_DEPTH {
                return Err(EthApiError::InvalidParams(EthSimBundleError::MaxDepth.to_string()));
            }

            // Determine inclusion and validity
            let inclusion = &current_bundle.inclusion;
            let validity = &current_bundle.validity;
            let refund_payouts =
                validity.as_ref().and_then(|v| v.refund_config.as_ref()).map_or(1, Vec::len);

            // Validate inclusion parameters
            let block_number = inclusion.block_number();
            let max_block_number = inclusion.max_block_number().unwrap_or(block_number);

            if max_block_number < block_number || block_number == 0 {
                return Err(EthApiError::InvalidParams(
                    EthSimBundleError::InvalidInclusion.to_string(),
                ));
            }

            // Validate bundle body size
            if current_bundle.bundle_body.len() > MAX_SIM_BUNDLE_ITEMS {
                return Err(EthApiError::InvalidParams(
                    EthSimBundleError::BundleTooLarge.to_string(),
                ));
            }

            // Validate validity and refund config
            if let Some(validity) = &current_bundle.validity {
                // Validate refund entries
                if let Some(refunds) = &validity.refund {
                    let mut total_percent = 0;
                    for refund in refunds {
                        if refund.body_idx as usize >= current_bundle.bundle_body.len() {
                            return Err(EthApiError::InvalidParams(
                                EthSimBundleError::InvalidValidity.to_string(),
                            ));
                        }
                        if 100 - total_percent < refund.percent {
                            return Err(EthApiError::InvalidParams(
                                EthSimBundleError::InvalidValidity.to_string(),
                            ));
                        }
                        total_percent += refund.percent;
                    }
                }

                // Validate refund configs
                if let Some(refund_configs) = &validity.refund_config {
                    let mut total_percent = 0;
                    for refund_config in refund_configs {
                        if 100 - total_percent < refund_config.percent {
                            return Err(EthApiError::InvalidParams(
                                EthSimBundleError::InvalidValidity.to_string(),
                            ));
                        }
                        total_percent += refund_config.percent;
                    }
                }
            }

            let body = &current_bundle.bundle_body;

            // Process items in the current bundle
            while idx < body.len() {
                match &body[idx] {
                    BundleItem::Tx { tx, can_revert } => {
                        let refund_percent =
                            validity.as_ref().and_then(|v| v.refund.as_ref()).and_then(|refunds| {
                                refunds.iter().find_map(|refund| {
                                    (refund.body_idx as usize == idx).then_some(refund.percent)
                                })
                            });

                        // Create FlattenedBundleItem with current inclusion and refund settings
                        let flattened_item = FlattenedBundleItem {
                            tx: tx.clone(),
                            can_revert: *can_revert,
                            inclusion: inclusion.clone(),
                            refund_percent,
                            refund_payouts,
                        };

                        items.push(flattened_item);
                        idx += 1;
                    }
                    BundleItem::Bundle { bundle } => {
                        // Push the current bundle and next index onto the stack to resume later
                        stack.push((current_bundle, idx + 1, depth));

                        // process the nested bundle next
                        stack.push((bundle, 0, depth + 1));
                        break;
                    }
                    BundleItem::Hash { hash: _ } => {
                        // Hash-only items are not allowed
                        return Err(EthApiError::InvalidParams(
                            EthSimBundleError::InvalidBundle.to_string(),
                        ));
                    }
                }
            }
        }

        Ok(items)
    }

    async fn sim_bundle_inner(
        &self,
        request: MevSendBundle,
        overrides: SimBundleOverrides,
        logs: bool,
    ) -> Result<SimBundleResponse, Eth::Error> {
        let SimBundleOverrides { parent_block, block_overrides, .. } = overrides;

        // A call gas limit of 0 disables the cap.
        let call_gas_limit = match self.eth_api().call_gas_limit() {
            0 => u64::MAX,
            limit => limit,
        };
        if let Some(gas_limit) = block_overrides.gas_limit &&
            gas_limit > call_gas_limit
        {
            return Err(
                EthApiError::InvalidTransaction(RpcInvalidTransactionError::GasTooHigh).into()
            )
        }

        // Parse and validate bundle
        // Also, flatten the bundle here so that its easier to process
        let flattened_bundle = self.parse_and_flatten_bundle(&request)?;

        let block_id = parent_block.unwrap_or(BlockId::latest());
        let (parent, _, parent_block_id) =
            self.eth_api().evm_env_and_recovered_block_at(block_id).await?;

        // The bundle is simulated in the block that builds on the parent, so derive the
        // environment of the next block, see
        // <https://github.com/flashbots/builder/blob/main/internal/ethapi/sbundle_api.go>
        let parent_header = parent.clone_sealed_header();
        let mut evm_env =
            self.eth_api().next_evm_env_with_overrides(&parent_header, Some(&block_overrides))?;
        evm_env.version_mut().memory_limit = self.eth_api().evm_memory_limit();

        let permit = self
            .eth_api()
            .acquire_owned_blocking_io()
            .await
            .map_err(|_| EthApiError::InternalEthError)?;

        let eth_api = self.inner.eth_api.clone();

        let sim_response = self
            .inner
            .eth_api
            .spawn_with_state_at_block(parent_block_id, move |_, mut db| {
                let _permit = permit;
                // apply overrides before reading the block values they may change
                apply_block_overrides(block_overrides, &mut db, &mut evm_env);

                let state_block = parent.number();
                let simulated_block_number = evm_env.block_env().number.saturating_to::<u64>();
                let simulated_block_timestamp =
                    evm_env.block_env().timestamp.saturating_to::<u64>();
                let coinbase = evm_env.block_env().beneficiary;
                let basefee = evm_env.block_env().basefee;

                let initial_coinbase_balance = db
                    .get_account(&coinbase)
                    .map_err(Eth::Error::from_eth_err)?
                    .map(|acc| acc.balance)
                    .unwrap_or_default();

                let mut block_gas = BundleBlockGas::new(&evm_env, call_gas_limit);
                let mut evm = eth_api.evm_config().evm_with_env(&mut db, evm_env);
                let mut coinbase_balance_before_tx = initial_coinbase_balance;
                let mut total_profit = U256::ZERO;
                let mut refundable_value = U256::ZERO;
                let mut flat_logs: Vec<Vec<Log>> = Vec::new();

                let mut log_index = 0;

                for (tx_index, item) in flattened_bundle.iter().enumerate() {
                    if is_cancelled() {
                        return Err(EthApiError::InternalEthError.into())
                    }

                    // Check inclusion constraints
                    let block_number = item.inclusion.block_number();
                    let max_block_number =
                        item.inclusion.max_block_number().unwrap_or(block_number);

                    if simulated_block_number < block_number ||
                        simulated_block_number > max_block_number
                    {
                        return Err(EthApiError::InvalidParams(
                            EthSimBundleError::InvalidInclusion.to_string(),
                        )
                        .into());
                    }

                    // Decode and recover a transaction only when the loop reaches it, so that the
                    // timeout and the gas limit also bound this work.
                    let tx = eth_api
                        .recover_raw_pooled_transaction(&item.tx)?
                        .map(<Eth::Pool as TransactionPool>::Transaction::pooled_into_consensus);

                    block_gas.ensure_fits(tx.inner())?;

                    let tx_hash = *tx.tx_hash();
                    let tx_env = eth_api.evm_config().tx_env(tx);
                    let result = evm.transact_commit(&tx_env).map_err(Eth::Error::from_evm_err)?;

                    if !result.status && !item.can_revert {
                        return Err(EthApiError::InvalidParams(
                            EthSimBundleError::BundleTransactionFailed.to_string(),
                        )
                        .into());
                    }

                    block_gas.record(&result);

                    let coinbase_balance_after_tx = evm
                        .account_info(&coinbase)
                        .map_err(Eth::Error::from_evm_err)?
                        .map(|acc| acc.balance)
                        .unwrap_or_default();

                    let coinbase_diff =
                        coinbase_balance_after_tx.saturating_sub(coinbase_balance_before_tx);
                    total_profit += coinbase_diff;

                    // Add to refundable value if this tx does not have a refund percent
                    if item.refund_percent.is_none() {
                        refundable_value += coinbase_diff;
                    }

                    // Update coinbase balance before next tx
                    coinbase_balance_before_tx = coinbase_balance_after_tx;

                    // Keep one log entry per executed transaction so we can rebuild the bundle
                    // tree in execution order after simulation.
                    if logs {
                        let tx_logs: Vec<Log> = result
                            .logs
                            .into_iter()
                            .map(|inner| {
                                let full_log = Log {
                                    inner,
                                    // the simulated block has no hash yet
                                    block_hash: None,
                                    block_number: Some(simulated_block_number),
                                    block_timestamp: Some(simulated_block_timestamp),
                                    transaction_hash: Some(tx_hash),
                                    transaction_index: Some(tx_index as u64),
                                    log_index: Some(log_index),
                                    removed: false,
                                };
                                log_index += 1;
                                full_log
                            })
                            .collect();
                        flat_logs.push(tx_logs);
                    }
                }

                let body_logs =
                    if logs { Self::build_bundle_logs(&request, &flat_logs)? } else { vec![] };

                let mut total_gas_used = block_gas.gas_used();

                // After processing all transactions, process refunds
                for item in &flattened_bundle {
                    if let Some(refund_percent) = item.refund_percent {
                        // Saturates so a huge base fee override fails the profit check instead
                        // of wrapping.
                        let payout_tx_fee = basefee
                            .saturating_mul(U256::from(SBUNDLE_PAYOUT_MAX_COST))
                            .saturating_mul(U256::from(item.refund_payouts));

                        // Add gas used for payout transactions
                        total_gas_used += SBUNDLE_PAYOUT_MAX_COST * item.refund_payouts as u64;

                        // Calculate allocated refundable value (payout value)
                        let payout_value =
                            refundable_value * U256::from(refund_percent) / U256::from(100);

                        if payout_tx_fee > payout_value {
                            return Err(EthApiError::InvalidParams(
                                EthSimBundleError::NegativeProfit.to_string(),
                            )
                            .into());
                        }

                        // Subtract payout value from total profit
                        total_profit = total_profit.checked_sub(payout_value).ok_or(
                            EthApiError::InvalidParams(
                                EthSimBundleError::NegativeProfit.to_string(),
                            ),
                        )?;
                    }
                }

                // Calculate mev gas price
                let mev_gas_price = if total_gas_used != 0 {
                    total_profit / U256::from(total_gas_used)
                } else {
                    U256::ZERO
                };

                Ok(SimBundleResponse {
                    success: true,
                    state_block,
                    error: None,
                    logs: Some(body_logs),
                    gas_used: total_gas_used,
                    mev_gas_price,
                    profit: total_profit,
                    refundable_value,
                    exec_error: None,
                    revert: None,
                })
            })
            .await?;

        Ok(sim_response)
    }
}

impl<Eth> MevSimApiServer for EthSimBundle<Eth>
where
    Eth: EthTransactions + LoadBlock + Call,
{
    async fn sim_bundle(
        &self,
        request: BoundedMevSendBundle,
        overrides: SimBundleOverrides,
    ) -> RpcResult<SimBundleResponse> {
        let request = request.0;
        trace!("mev_simBundle called, request: {:?}, overrides: {:?}", request, overrides);

        let override_timeout = overrides.timeout;

        let timeout = override_timeout
            .map(Duration::from_secs)
            .map(|d| d.min(MAX_SIM_TIMEOUT))
            .unwrap_or(DEFAULT_SIM_TIMEOUT);

        let bundle_res = reth_concurrency::_async::time::timeout(
            timeout,
            Self::sim_bundle_inner(self, request, overrides, true),
        )
        .await
        .map_err(|_| EthApiError::InvalidParams(EthSimBundleError::BundleTimeout.to_string()))?;

        bundle_res.map_err(Into::into)
    }
}

/// Container type for `EthSimBundle` internals
#[derive(Debug)]
struct EthSimBundleInner<Eth> {
    /// Access to commonly used code of the `eth` namespace
    eth_api: Eth,
    // restrict the number of concurrent tracing calls.
    #[expect(dead_code)]
    blocking_task_guard: BlockingTaskGuard,
}

impl<Eth> std::fmt::Debug for EthSimBundle<Eth> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EthSimBundle").finish_non_exhaustive()
    }
}

impl<Eth> Clone for EthSimBundle<Eth> {
    fn clone(&self) -> Self {
        Self { inner: Arc::clone(&self.inner) }
    }
}

/// [`EthSimBundle`] specific errors.
#[derive(Debug, thiserror::Error)]
pub enum EthSimBundleError {
    /// Thrown when max depth is reached
    #[error("max depth reached")]
    MaxDepth,
    /// Thrown when a bundle is unmatched
    #[error("unmatched bundle")]
    UnmatchedBundle,
    /// Thrown when a bundle is too large
    #[error("bundle too large")]
    BundleTooLarge,
    /// Thrown when validity is invalid
    #[error("invalid validity")]
    InvalidValidity,
    /// Thrown when inclusion is invalid
    #[error("invalid inclusion")]
    InvalidInclusion,
    /// Thrown when a bundle is invalid
    #[error("invalid bundle")]
    InvalidBundle,
    /// Thrown when a bundle simulation times out
    #[error("bundle simulation timed out")]
    BundleTimeout,
    /// Thrown when a transaction is reverted in a bundle
    #[error("bundle transaction failed")]
    BundleTransactionFailed,
    /// Thrown when a bundle simulation returns negative profit
    #[error("bundle simulation returned negative profit")]
    NegativeProfit,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        eth::bundle::{EthBundle, EthBundleError},
        EthApiBuilder,
    };
    use alloy_consensus::{transaction::SignerRecoverable, TxEip1559, TxEip8141};
    use alloy_eips::{
        eip1559::INITIAL_BASE_FEE,
        eip2718::Encodable2718,
        eip8141::{Frame, FrameLimits, FrameMode},
    };
    use alloy_genesis::{Genesis, GenesisAccount};
    use alloy_primitives::{bytes, Address, Bytes, TxKind, B256};
    use alloy_rpc_types_eth::BlockOverrides;
    use alloy_rpc_types_mev::{
        EthCallBundle, Inclusion, ProtocolVersion, Refund, RefundConfig, Validity,
    };
    use jsonrpsee::types::ErrorObjectOwned;
    use reth_chainspec::{ChainSpecBuilder, ChainSpecProvider};
    use reth_db_common::init::init_genesis;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_network_api::noop::NoopNetwork;
    use reth_provider::{
        providers::BlockchainProvider,
        test_utils::{
            create_test_provider_factory_with_chain_spec, ExtendedAccount, MockEthProvider,
        },
    };
    use reth_testing_utils::{
        generators,
        generators::{generate_key, sign_tx_with_key_pair},
    };
    use reth_transaction_pool::{noop::NoopTransactionPool, test_utils::testing_pool};

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn sim_bundle_uses_next_block_env_and_overrides() {
        let contract = Address::repeat_byte(0xaa);
        let coinbase = Address::repeat_byte(0x11);
        let overridden_coinbase = Address::repeat_byte(0x22);
        let mut rng = generators::rng();
        let tx = sign_tx_with_key_pair(
            generate_key(&mut rng),
            reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                chain_id: 1,
                nonce: 0,
                gas_limit: 100_000,
                max_fee_per_gas: 2_000_000_000,
                max_priority_fee_per_gas: 1_000_000_000,
                to: TxKind::Call(contract),
                ..Default::default()
            }),
        );
        let sender = tx.recover_signer().unwrap();

        // Log NUMBER, TIMESTAMP, BASEFEE and COINBASE as topics, in that order.
        let code = Bytes::from_static(&[0x41, 0x48, 0x42, 0x43, 0x5f, 0x5f, 0xa4, 0x00]);
        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_timestamp(100)
            .with_base_fee(Some(1_000_000_000))
            .with_coinbase(coinbase)
            .extend_accounts([
                (sender, GenesisAccount::default().with_balance(U256::from(10u128.pow(18)))),
                (contract, GenesisAccount::default().with_code(Some(code))),
                (
                    overridden_coinbase,
                    GenesisAccount::default().with_balance(U256::from(10u128.pow(18))),
                ),
            ]);
        let chain_spec =
            Arc::new(ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();

        let eth_api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build();
        let api = EthSimBundle::new(eth_api, BlockingTaskGuard::new(4));

        let bundle = |block| MevSendBundle {
            protocol_version: ProtocolVersion::V0_1,
            inclusion: Inclusion::at_block(block),
            bundle_body: vec![BundleItem::Tx { tx: tx.encoded_2718().into(), can_revert: false }],
            validity: None,
            privacy: None,
        };

        for (overrides, number, timestamp, base_fee, beneficiary) in [
            (SimBundleOverrides::default(), 1, 112, 875_000_000, coinbase),
            (
                SimBundleOverrides {
                    parent_block: Some(BlockId::number(0)),
                    block_overrides: BlockOverrides {
                        number: Some(U256::from(2)),
                        time: Some(200),
                        base_fee: Some(U256::from(1_500_000_000)),
                        coinbase: Some(overridden_coinbase),
                        ..Default::default()
                    },
                    ..Default::default()
                },
                2,
                200,
                1_500_000_000,
                overridden_coinbase,
            ),
        ] {
            let response = api.sim_bundle(bundle(number).into(), overrides.clone()).await.unwrap();
            assert!(response.success);
            assert_eq!(response.state_block, 0);
            let tip = (2_000_000_000u64 - base_fee).min(1_000_000_000);
            assert_eq!(response.profit, U256::from(response.gas_used) * U256::from(tip));
            assert_eq!(response.refundable_value, response.profit);
            assert_eq!(response.mev_gas_price, U256::from(tip));

            let logs = response.logs.unwrap();
            assert_eq!(logs.len(), 1);
            let tx_logs = logs[0].tx_logs.as_ref().unwrap();
            assert_eq!(tx_logs.len(), 1);
            let log = &tx_logs[0];
            assert_eq!(
                log.inner.topics(),
                &[
                    B256::from(U256::from(number)),
                    B256::from(U256::from(timestamp)),
                    B256::from(U256::from(base_fee)),
                    beneficiary.into_word(),
                ]
            );
            assert_eq!(log.block_hash, None);
            assert_eq!(log.block_number, Some(number));
            assert_eq!(log.block_timestamp, Some(timestamp));
            assert_eq!(log.transaction_hash, Some(*tx.tx_hash()));
            assert_eq!(log.transaction_index, Some(0));
            assert_eq!(log.log_index, Some(0));

            // Nonzero inclusion bounds reach the simulation check instead of failing parsing.
            let err =
                api.sim_bundle(bundle(number + 1).into(), overrides.clone()).await.unwrap_err();
            assert!(err.message().contains("invalid inclusion"), "{err}");
            if number > 1 {
                let err = api.sim_bundle(bundle(number - 1).into(), overrides).await.unwrap_err();
                assert!(err.message().contains("invalid inclusion"), "{err}");
            }
        }

        // The RPC rejects the first item past the budget before alloy decodes the body, which
        // would otherwise fail on the empty item.
        let body = [r#"{"tx":"0x00","canRevert":false}"#; MAX_SIM_BUNDLE_ITEMS].join(",");
        let request = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"mev_simBundle","params":[{{"version":"v0.1","inclusion":{{"block":"0x1"}},"body":[{body},{{}}]}},{{}}]}}"#
        );
        let (response, _) = api.into_rpc().raw_json_request(&request, 1).await.unwrap();
        assert_eq!(
            response,
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32602,"message":"bundle item count exceeds limit 50 at line 1 column 1654"}}"#
        );
    }

    fn create_test_bundle(tx_bytes: Vec<Bytes>) -> MevSendBundle {
        let body: Vec<BundleItem> =
            tx_bytes.into_iter().map(|tx| BundleItem::Tx { tx, can_revert: false }).collect();
        MevSendBundle {
            bundle_body: body,
            inclusion: Inclusion { block: 1, max_block: None },
            validity: None,
            privacy: None,
            protocol_version: ProtocolVersion::V0_1,
        }
    }

    fn create_nested_bundle(outer_tx: Bytes, inner_txs: Vec<Bytes>) -> MevSendBundle {
        let inner_bundle = create_test_bundle(inner_txs);
        MevSendBundle {
            bundle_body: vec![
                BundleItem::Tx { tx: outer_tx, can_revert: false },
                BundleItem::Bundle { bundle: inner_bundle },
            ],
            inclusion: Inclusion { block: 1, max_block: None },
            validity: None,
            privacy: None,
            protocol_version: ProtocolVersion::V0_1,
        }
    }

    fn create_bundle_with_body(bundle_body: Vec<BundleItem>) -> MevSendBundle {
        MevSendBundle {
            bundle_body,
            inclusion: Inclusion { block: 1, max_block: None },
            validity: None,
            privacy: None,
            protocol_version: ProtocolVersion::V0_1,
        }
    }

    fn create_bundle_logs(log_counts: &[usize]) -> Vec<Vec<Log>> {
        log_counts.iter().map(|count| vec![Log::default(); *count]).collect()
    }

    fn assert_unmatched_bundle(result: Result<Vec<SimBundleLogs>, EthApiError>) {
        assert!(matches!(
            result,
            Err(EthApiError::InvalidParams(ref message))
                if message == &EthSimBundleError::UnmatchedBundle.to_string()
        ));
    }

    #[test]
    fn test_build_bundle_logs_single_tx() {
        let bundle = create_test_bundle(vec![Bytes::from(vec![0x01, 0x02, 0x03])]);
        let result =
            EthSimBundle::<()>::build_bundle_logs(&bundle, &create_bundle_logs(&[1])).unwrap();

        assert_eq!(result.len(), 1);
        assert!(result[0].tx_logs.is_some());
        assert!(result[0].bundle_logs.is_none());
        assert_eq!(result[0].tx_logs.as_ref().unwrap().len(), 1);
    }

    #[test]
    fn test_build_bundle_logs_empty_bundle() {
        let bundle = create_test_bundle(vec![]);
        let result = EthSimBundle::<()>::build_bundle_logs(&bundle, &[]).unwrap();

        assert!(result.is_empty());
    }

    #[test]
    fn test_build_bundle_logs_nested_bundle() {
        let outer_tx = Bytes::from(vec![0x01, 0x02, 0x03]);
        let inner_tx1 = Bytes::from(vec![0x04, 0x05, 0x06]);
        let inner_tx2 = Bytes::from(vec![0x07, 0x08, 0x09]);
        let bundle = create_nested_bundle(outer_tx, vec![inner_tx1, inner_tx2]);
        let result =
            EthSimBundle::<()>::build_bundle_logs(&bundle, &create_bundle_logs(&[1, 1, 2]))
                .unwrap();

        assert_eq!(result.len(), 2);
        assert!(result[0].tx_logs.is_some());
        assert!(result[0].bundle_logs.is_none());
        assert_eq!(result[0].tx_logs.as_ref().unwrap().len(), 1);

        assert!(result[1].tx_logs.is_none());
        assert!(result[1].bundle_logs.is_some());

        let nested_logs = result[1].bundle_logs.as_ref().unwrap();
        assert_eq!(nested_logs.len(), 2);
        assert!(nested_logs[0].tx_logs.is_some());
        assert_eq!(nested_logs[0].tx_logs.as_ref().unwrap().len(), 1);
        assert!(nested_logs[1].tx_logs.is_some());
        assert_eq!(nested_logs[1].tx_logs.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_build_bundle_logs_duplicate_transactions_same_level() {
        let duplicate_tx = Bytes::from(vec![0x01, 0x02, 0x03]);
        let bundle = create_test_bundle(vec![duplicate_tx.clone(), duplicate_tx]);
        let result =
            EthSimBundle::<()>::build_bundle_logs(&bundle, &create_bundle_logs(&[1, 2])).unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].tx_logs.as_ref().unwrap().len(), 1);
        assert_eq!(result[1].tx_logs.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_build_bundle_logs_duplicate_transactions_across_nested_bundles() {
        let duplicate_tx = Bytes::from(vec![0x01, 0x02, 0x03]);
        let bundle = create_nested_bundle(duplicate_tx.clone(), vec![duplicate_tx]);
        let result =
            EthSimBundle::<()>::build_bundle_logs(&bundle, &create_bundle_logs(&[1, 2])).unwrap();

        assert_eq!(result.len(), 2);
        assert!(result[1].bundle_logs.is_some());
        assert_eq!(result[0].tx_logs.as_ref().unwrap().len(), 1);

        let nested_logs = result[1].bundle_logs.as_ref().unwrap();
        assert_eq!(nested_logs.len(), 1);
        assert_eq!(nested_logs[0].tx_logs.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_build_bundle_logs_root_with_only_nested_bundles() {
        let first_nested = create_test_bundle(vec![Bytes::from(vec![0x01])]);
        let second_nested =
            create_test_bundle(vec![Bytes::from(vec![0x02]), Bytes::from(vec![0x03])]);
        let bundle = create_bundle_with_body(vec![
            BundleItem::Bundle { bundle: first_nested },
            BundleItem::Bundle { bundle: second_nested },
        ]);
        let result =
            EthSimBundle::<()>::build_bundle_logs(&bundle, &create_bundle_logs(&[1, 1, 2]))
                .unwrap();

        assert_eq!(result.len(), 2);
        assert!(result[0].tx_logs.is_none());
        assert!(result[1].tx_logs.is_none());

        let first_nested_logs = result[0].bundle_logs.as_ref().unwrap();
        assert_eq!(first_nested_logs.len(), 1);
        assert_eq!(first_nested_logs[0].tx_logs.as_ref().unwrap().len(), 1);

        let second_nested_logs = result[1].bundle_logs.as_ref().unwrap();
        assert_eq!(second_nested_logs.len(), 2);
        assert_eq!(second_nested_logs[0].tx_logs.as_ref().unwrap().len(), 1);
        assert_eq!(second_nested_logs[1].tx_logs.as_ref().unwrap().len(), 2);
    }

    #[test]
    fn test_build_bundle_logs_deeply_nested_bundle() {
        let leaf_bundle = create_test_bundle(vec![Bytes::from(vec![0x03])]);
        let middle_bundle = create_bundle_with_body(vec![
            BundleItem::Tx { tx: Bytes::from(vec![0x02]), can_revert: false },
            BundleItem::Bundle { bundle: leaf_bundle },
        ]);
        let root_bundle = create_bundle_with_body(vec![
            BundleItem::Tx { tx: Bytes::from(vec![0x01]), can_revert: false },
            BundleItem::Bundle { bundle: middle_bundle },
        ]);
        let result =
            EthSimBundle::<()>::build_bundle_logs(&root_bundle, &create_bundle_logs(&[1, 2, 3]))
                .unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].tx_logs.as_ref().unwrap().len(), 1);

        let middle_logs = result[1].bundle_logs.as_ref().unwrap();
        assert_eq!(middle_logs.len(), 2);
        assert_eq!(middle_logs[0].tx_logs.as_ref().unwrap().len(), 2);

        let leaf_logs = middle_logs[1].bundle_logs.as_ref().unwrap();
        assert_eq!(leaf_logs.len(), 1);
        assert_eq!(leaf_logs[0].tx_logs.as_ref().unwrap().len(), 3);
    }

    #[test]
    fn test_build_bundle_logs_mismatched_flat_logs() {
        let bundle = create_test_bundle(vec![Bytes::from(vec![0x01, 0x02, 0x03])]);

        assert_unmatched_bundle(EthSimBundle::<()>::build_bundle_logs(&bundle, &[]));
        assert_unmatched_bundle(EthSimBundle::<()>::build_bundle_logs(
            &bundle,
            &create_bundle_logs(&[1, 2]),
        ));
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn bundle_rpcs_reserve_frame_execution_and_state_gas_separately() {
        let sender = Address::repeat_byte(0x11);
        let genesis = Genesis::default().with_gas_limit(1_000_000).with_base_fee(Some(0));
        let chain = ChainSpecBuilder::mainnet().bogota_activated().genesis(genesis).build();
        let provider = MockEthProvider::default().with_chain_spec(chain).with_genesis_block();
        // The sender approves both execution and payment.
        provider.add_account(
            sender,
            ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("60035f5faa00")),
        );
        let mut tx = TxEip8141 {
            chain_id: 1,
            sender,
            nonce_keys: Some(vec![]),
            frames: vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                limits: FrameLimits { execution: 600_000, state: 600_000 },
                ..Default::default()
            }],
            ..Default::default()
        };
        let evm = EthEvmConfig::new(provider.chain_spec());
        let eth_api = EthApiBuilder::new(
            provider,
            NoopTransactionPool::default(),
            NoopNetwork::default(),
            evm,
        )
        .gas_cap(tx.gas_limit().into())
        .build();
        let raw = Bytes::from(tx.encoded_2718());
        let response = EthBundle::new(eth_api.clone(), BlockingTaskGuard::new(4))
            .call_bundle(EthCallBundle::from_raw_txs([raw.clone()]).with_block_number(1))
            .await
            .unwrap();
        let api = EthSimBundle::new(eth_api, BlockingTaskGuard::new(4));
        let simulate =
            |txs| api.sim_bundle(create_test_bundle(txs).into(), SimBundleOverrides::default());
        let result = simulate(vec![raw.clone()]).await.unwrap();
        assert!(result.success);
        assert_eq!(result.gas_used, response.total_gas_used);

        // After the first transaction both block pools still have room, but the RPC cap does not.
        assert_eq!(
            simulate(vec![raw.clone(), raw]).await.unwrap_err(),
            ErrorObjectOwned::from(EthApiError::InvalidParams(
                "frame transaction exceeds the RPC gas cap".into()
            ))
        );

        // Keep the combined reservation fixed while exceeding each block pool in turn.
        for (execution, state) in [(1_000_000, 200_000), (199_999, 1_000_001)] {
            tx.frames[0].limits = FrameLimits { execution, state };
            assert_eq!(
                simulate(vec![tx.encoded_2718().into()]).await.unwrap_err(),
                ErrorObjectOwned::from(EthApiError::InvalidParams(
                    EthBundleError::BundleGasLimitExceeded(1_000_000).to_string()
                ))
            );
        }
    }

    /// The bundle's gas budget is capped at the RPC call gas limit, and a limit of 0 disables the
    /// cap.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn sim_bundle_caps_gas_at_call_gas_limit() {
        let mut rng = generators::rng();
        let key = generate_key(&mut rng);
        let txs: Vec<_> = (0..2)
            .map(|nonce| {
                sign_tx_with_key_pair(
                    key,
                    reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                        chain_id: 1,
                        nonce,
                        gas_limit: 21_000,
                        max_fee_per_gas: INITIAL_BASE_FEE as u128,
                        to: TxKind::Call(Address::random()),
                        ..Default::default()
                    }),
                )
            })
            .collect();
        let sender = txs[0].recover_signer().unwrap();

        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_base_fee(Some(INITIAL_BASE_FEE as u128))
            .extend_accounts([(
                sender,
                GenesisAccount::default().with_balance(U256::from(10u128.pow(18))),
            )]);
        let chain_spec =
            Arc::new(ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();
        let api = |gas_cap: u64| {
            let eth_api = EthApiBuilder::new(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .gas_cap(gas_cap.into())
            .build();
            EthSimBundle::new(eth_api, BlockingTaskGuard::new(4))
        };
        let bundle = create_test_bundle(txs.iter().map(|tx| tx.encoded_2718().into()).collect());
        let overrides = SimBundleOverrides {
            block_overrides: BlockOverrides { gas_limit: Some(21_001), ..Default::default() },
            ..Default::default()
        };

        let capped = api(21_000);
        assert_eq!(
            capped.sim_bundle(bundle.clone().into(), overrides).await.unwrap_err(),
            ErrorObjectOwned::from(EthApiError::InvalidTransaction(
                RpcInvalidTransactionError::GasTooHigh
            ))
        );
        assert_eq!(
            capped
                .sim_bundle(bundle.clone().into(), SimBundleOverrides::default())
                .await
                .unwrap_err(),
            ErrorObjectOwned::from(EthApiError::InvalidParams(
                EthBundleError::BundleGasLimitExceeded(21_000).to_string()
            ))
        );
        let response =
            api(0).sim_bundle(bundle.into(), SimBundleOverrides::default()).await.unwrap();
        assert_eq!(response.gas_used, 42_000);
    }

    /// A transaction is decoded and its sender recovered only when the loop reaches it, so the
    /// gas limit rejects the bundle before it looks at the transactions that follow.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn sim_bundle_recovers_transactions_as_it_reaches_them() {
        let mut rng = generators::rng();
        let tx = sign_tx_with_key_pair(
            generate_key(&mut rng),
            reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                chain_id: 1,
                gas_limit: 21_000,
                max_fee_per_gas: INITIAL_BASE_FEE as u128,
                to: TxKind::Call(Address::random()),
                ..Default::default()
            }),
        );
        let sender = tx.recover_signer().unwrap();

        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_base_fee(Some(INITIAL_BASE_FEE as u128))
            .extend_accounts([(
                sender,
                GenesisAccount::default().with_balance(U256::from(10u128.pow(18))),
            )]);
        let chain_spec =
            Arc::new(ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();
        let eth_api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build();
        let api = EthSimBundle::new(eth_api, BlockingTaskGuard::new(4));

        // The second transaction does not decode.
        let bundle = create_test_bundle(vec![tx.encoded_2718().into(), vec![0xff].into()]);

        let overrides = SimBundleOverrides {
            block_overrides: BlockOverrides { gas_limit: Some(20_999), ..Default::default() },
            ..Default::default()
        };
        assert_eq!(
            api.sim_bundle(bundle.clone().into(), overrides).await.unwrap_err(),
            ErrorObjectOwned::from(EthApiError::InvalidParams(
                EthBundleError::BundleGasLimitExceeded(20_999).to_string()
            ))
        );

        assert_eq!(
            api.sim_bundle(bundle.into(), SimBundleOverrides::default()).await.unwrap_err(),
            ErrorObjectOwned::from(EthApiError::FailedToDecodeSignedTransaction)
        );
    }

    /// Refunds charge one payout per refund config, or a single payout to the signer without one.
    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn sim_bundle_charges_payout_per_refund_config() {
        let coinbase = Address::repeat_byte(0x11);
        let mut rng = generators::rng();
        let key = generate_key(&mut rng);
        // Pays `value` to the coinbase, then sends a plain transfer.
        let txs = |value: U256, max_fee_per_gas: u128| -> Vec<_> {
            [(0, coinbase, value), (1, Address::random(), U256::ZERO)]
                .into_iter()
                .map(|(nonce, to, value)| {
                    sign_tx_with_key_pair(
                        key,
                        reth_ethereum_primitives::Transaction::Eip1559(TxEip1559 {
                            chain_id: 1,
                            nonce,
                            gas_limit: 21_000,
                            max_fee_per_gas,
                            to: TxKind::Call(to),
                            value,
                            ..Default::default()
                        }),
                    )
                })
                .collect()
        };
        let coinbase_payment = U256::from(10u128.pow(17));
        let bundle_txs = txs(coinbase_payment, INITIAL_BASE_FEE as u128);
        let sender = bundle_txs[0].recover_signer().unwrap();

        let genesis = Genesis::default()
            .with_gas_limit(30_000_000)
            .with_base_fee(Some(INITIAL_BASE_FEE as u128))
            .with_coinbase(coinbase)
            .extend_accounts([(
                sender,
                GenesisAccount::default().with_balance(U256::from(u128::MAX)),
            )]);
        let chain_spec =
            Arc::new(ChainSpecBuilder::mainnet().cancun_activated().genesis(genesis).build());
        let factory = create_test_provider_factory_with_chain_spec(chain_spec);
        init_genesis(&factory).unwrap();
        let provider = BlockchainProvider::new(factory).unwrap();
        let eth_api = EthApiBuilder::new(
            provider.clone(),
            testing_pool(),
            NoopNetwork::default(),
            EthEvmConfig::new(provider.chain_spec()),
        )
        .build();
        let api = EthSimBundle::new(eth_api, BlockingTaskGuard::new(4));

        for (refund_config, payouts) in [
            (None, 1),
            (
                Some(vec![
                    RefundConfig { address: Address::random(), percent: 50 },
                    RefundConfig { address: Address::random(), percent: 50 },
                ]),
                2,
            ),
        ] {
            let mut bundle =
                create_test_bundle(bundle_txs.iter().map(|tx| tx.encoded_2718().into()).collect());
            bundle.validity = Some(Validity {
                refund: Some(vec![Refund { body_idx: 1, percent: 50 }]),
                refund_config,
            });

            let response =
                api.sim_bundle(bundle.into(), SimBundleOverrides::default()).await.unwrap();
            assert_eq!(response.gas_used, 42_000 + SBUNDLE_PAYOUT_MAX_COST * payouts);
            assert_eq!(response.refundable_value, coinbase_payment);
        }

        // The payout is charged at the base fee override as given: the refund covers it at
        // `u64::MAX`, but not at this base fee.
        let base_fee = U256::from(1u128 << 100);
        let override_txs = txs(U256::from(10u128.pow(30)), base_fee.to::<u128>() * 2);
        let mut bundle =
            create_test_bundle(override_txs.iter().map(|tx| tx.encoded_2718().into()).collect());
        bundle.validity = Some(Validity {
            refund: Some(vec![Refund { body_idx: 1, percent: 50 }]),
            refund_config: None,
        });
        let overrides = SimBundleOverrides {
            block_overrides: BlockOverrides { base_fee: Some(base_fee), ..Default::default() },
            ..Default::default()
        };
        assert_eq!(
            api.sim_bundle(bundle.into(), overrides).await.unwrap_err(),
            ErrorObjectOwned::from(EthApiError::InvalidParams(
                EthSimBundleError::NegativeProfit.to_string()
            ))
        );
    }
}
