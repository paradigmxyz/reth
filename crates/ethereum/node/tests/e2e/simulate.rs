use alloy_eips::{
    eip4895::{Withdrawal, Withdrawals, GWEI_TO_WEI},
    eip7825::MAX_TX_GAS_LIMIT_OSAKA,
};
use alloy_primitives::{address, b256, bytes, Address, B256, U256};
use alloy_provider::Provider;
use alloy_rpc_types_eth::{
    simulate::{SimBlock, SimulatePayload, SimulatedBlock},
    state::{AccountOverride, StateOverride, StateOverridesBuilder},
    BlockOverrides, TransactionRequest, TransactionTrait as _,
};
use reth_chainspec::{EthereumHardfork, ForkCondition};
use reth_e2e_test_utils::{test_chain_spec_builder, E2ETestSetupExt};
use reth_node_ethereum::EthereumNode;
use std::sync::Arc;

/// Versioned hash for the blob calls in these tests.
const BLOB_HASH: B256 = b256!("0x0100000000000000000000000000000000000000000000000000000000000001");

#[reth_concurrency::test]
async fn test_simulate_v1_transfer_logs_across_amsterdam() -> eyre::Result<()> {
    let chain_spec =
        Arc::new(test_chain_spec_builder().osaka_activated().with_amsterdam_at(24).build());
    let (node, _) = EthereumNode::test_setup(1, chain_spec).build_single().await?;
    let provider = node.rpc_provider();
    let from = Address::with_last_byte(0x41);
    let to = Address::with_last_byte(0x42);
    let reverting = Address::with_last_byte(0x43);
    let call_block = SimBlock::default()
        .with_state_overrides(StateOverride::from_iter([
            (from, AccountOverride::default().with_balance(U256::from(100)).with_nonce(0)),
            (reverting, AccountOverride::default().with_code(bytes!("5f5ffd"))),
        ]))
        .call(TransactionRequest::default().from(from).to(to).value(U256::ONE))
        .call(TransactionRequest::default().from(from).to(reverting).value(U256::ONE));
    let mut untraced: Option<Vec<SimulatedBlock>> = None;
    for trace_transfers in [false, true] {
        let mut payload = SimulatePayload::default()
            .extend(call_block.clone())
            .extend(call_block.clone())
            .extend(call_block.clone());
        payload.trace_transfers = trace_transfers;
        let result: Vec<SimulatedBlock> =
            provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;
        assert_eq!(result.len(), 3);
        for (index, block) in result.iter().enumerate() {
            assert_eq!(block.inner.header.timestamp, (index as u64 + 1) * 12);
            assert!(block.calls[0].status);
            let logs = &block.calls[0].logs;
            if index == 0 && !trace_transfers {
                assert!(logs.is_empty());
            } else {
                assert_eq!(logs.len(), 1);
                let emitter =
                    if index == 0 { Address::repeat_byte(0xee) } else { evm2::evm::SYSTEM_ADDRESS };
                assert_eq!(logs[0].address(), emitter);
            }
            assert!(!block.calls[1].status);
            assert!(block.calls[1].logs.is_empty());
            if index > 0 {
                assert!(!block.inner.header.logs_bloom.is_zero());
                if let Some(untraced) = &untraced {
                    assert_eq!(logs[0].inner, untraced[index].calls[0].logs[0].inner);
                    assert_eq!(
                        block.inner.header.logs_bloom,
                        untraced[index].inner.header.logs_bloom
                    );
                    assert_eq!(
                        block.inner.header.receipts_root,
                        untraced[index].inner.header.receipts_root
                    );
                }
            }
        }
        untraced = Some(result);
    }
    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_block_access_list_hash_across_amsterdam() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();
    let chain_spec =
        Arc::new(test_chain_spec_builder().osaka_activated().with_amsterdam_at(24).build());
    let (node, _) = EthereumNode::test_setup(1, chain_spec).build_single().await?;
    let provider = node.rpc_provider();
    let from = Address::with_last_byte(0x41);
    let contract = Address::with_last_byte(0x42);
    let state_overrides = StateOverride::from_iter([
        (from, AccountOverride::default().with_nonce(0)),
        (contract, AccountOverride::default().with_code(bytes!("0x5f545f5260205ff3"))),
    ]);
    let call_block = SimBlock::default()
        .with_state_overrides(state_overrides)
        .call(TransactionRequest::default().from(from).to(contract));

    for trace_transfers in [false, true] {
        let mut payload = SimulatePayload::default()
            .extend(SimBlock::default())
            .extend(call_block.clone())
            .extend(call_block.clone())
            .extend(SimBlock::default());
        payload.trace_transfers = trace_transfers;
        let result: Vec<SimulatedBlock> =
            provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;
        assert_eq!(result.len(), 4);
        assert_eq!(result[0].inner.header.block_access_list_hash, None);
        let bal_hash = result[1].inner.header.block_access_list_hash.expect("Amsterdam BAL hash");
        assert!(result[1].calls[0].status);
        assert!(result[2].calls[0].status);
        // Identical calls with the same initial state must reset their BAL indices each block.
        assert_eq!(result[2].inner.header.block_access_list_hash, Some(bal_hash));
        let empty_hash =
            result[3].inner.header.block_access_list_hash.expect("empty block BAL hash");
        assert_ne!(bal_hash, empty_hash);
        for pair in result.windows(2) {
            assert_eq!(pair[1].inner.header.parent_hash, pair[0].inner.header.hash);
        }
        for block in &result {
            assert_eq!(block.inner.header.hash, block.inner.header.inner.hash_slow());
        }
    }
    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_no_fields_call_defaults_to_remaining_block_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let first_tx_gas_limit = 21_000;
    let sim_block = SimBlock::default()
        .call(TransactionRequest::default().to(Address::ZERO).gas_limit(first_tx_gas_limit))
        .call(TransactionRequest::default());
    let payload = SimulatePayload::default().with_full_transactions().extend(sim_block);

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].calls.len(), 2);
    assert!(result[0].calls.iter().all(|call| call.status));

    let block = &result[0].inner;
    let txs = block.transactions.as_transactions().expect("expected full transactions");
    assert_eq!(txs.len(), 2);
    assert_eq!(txs[0].gas_limit(), first_tx_gas_limit);

    let expected_remaining_gas = block.header.inner.gas_limit - result[0].calls[0].gas_used;
    assert_eq!(txs[1].gas_limit(), expected_remaining_gas);

    Ok(())
}

async fn assert_validation_default_gas(fork: EthereumHardfork, expected: u64) -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) = EthereumNode::test_setup_for(fork).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let from = address!("0xc000000000000000000000000000000000000000");
    let state_overrides =
        StateOverridesBuilder::default().with_balance(from, U256::from(1_000_000_000u64)).build();
    let tx = TransactionRequest::default()
        .from(from)
        .max_fee_per_gas(0)
        .max_priority_fee_per_gas(0)
        .nonce(0)
        // Create an empty contract so Amsterdam exercises the state-gas reservoir.
        .input(bytes!("0x60006000f3").into());
    let sim_block = SimBlock::default()
        .with_block_overrides(BlockOverrides {
            gas_limit: Some(30_000_000),
            base_fee: Some(U256::ZERO),
            ..Default::default()
        })
        .with_state_overrides(state_overrides)
        .call(tx);
    let payload =
        SimulatePayload::default().with_validation().with_full_transactions().extend(sim_block);

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert_eq!(result.len(), 1);
    assert_eq!(result[0].calls.len(), 1);
    assert!(result[0].calls[0].status);
    let txs = result[0].inner.transactions.as_transactions().expect("expected full transactions");
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0].gas_limit(), expected);

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_validation_omitted_gas_uses_remaining_gas_prague() -> eyre::Result<()> {
    assert_validation_default_gas(EthereumHardfork::Prague, 30_000_000).await
}

#[reth_concurrency::test]
async fn test_simulate_v1_validation_omitted_gas_uses_tx_gas_cap_osaka() -> eyre::Result<()> {
    assert_validation_default_gas(EthereumHardfork::Osaka, MAX_TX_GAS_LIMIT_OSAKA).await
}

#[reth_concurrency::test]
async fn test_simulate_v1_tx_gas_cap_osaka() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Osaka).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let call = TransactionRequest::default()
        .to(Address::with_last_byte(0x42))
        .max_fee_per_gas(0)
        .max_priority_fee_per_gas(0);
    let payload = |validation: bool, gas_limit: u64| {
        let sim_block = SimBlock::default()
            .with_block_overrides(BlockOverrides {
                gas_limit: Some(30_000_000),
                base_fee: Some(U256::ZERO),
                ..Default::default()
            })
            .call(call.clone().gas_limit(gas_limit));
        let mut payload = SimulatePayload::default().with_full_transactions().extend(sim_block);
        payload.validation = validation;
        payload
    };

    for (validation, gas_limit) in
        [(true, MAX_TX_GAS_LIMIT_OSAKA), (false, MAX_TX_GAS_LIMIT_OSAKA + 1)]
    {
        let result: Vec<SimulatedBlock> = provider
            .raw_request("eth_simulateV1".into(), (&payload(validation, gas_limit), "latest"))
            .await?;
        assert!(result[0].calls[0].status);
        let txs =
            result[0].inner.transactions.as_transactions().expect("expected full transactions");
        assert_eq!(txs[0].gas_limit(), gas_limit);
    }

    // An RPC gas cap at the transaction gas cap must not hide the gas that the call asked for.
    let (capped_node, _) = EthereumNode::test_setup_for(EthereumHardfork::Osaka)
        .with_rpc_modifier(|mut rpc| {
            rpc.rpc_gas_cap = MAX_TX_GAS_LIMIT_OSAKA;
            rpc
        })
        .build_single()
        .await?;
    for provider in [provider, capped_node.rpc_provider_with_wallet(wallet.signer(0))] {
        // The second gas limit is also above the block gas limit: the cap is checked first.
        for gas_limit in [MAX_TX_GAS_LIMIT_OSAKA + 1, 30_000_001] {
            let err = provider
                .raw_request::<_, Vec<SimulatedBlock>>(
                    "eth_simulateV1".into(),
                    (&payload(true, gas_limit), "latest"),
                )
                .await
                .unwrap_err();
            let err = err.as_error_resp().expect("expected an error response");
            assert_eq!(err.code, -32602);
            assert_eq!(
                err.message,
                format!(
                    "transaction gas limit too high (cap: {MAX_TX_GAS_LIMIT_OSAKA}, tx: {gas_limit})"
                )
            );
        }
    }

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_validation_omitted_gas_uses_remaining_gas_amsterdam() -> eyre::Result<()>
{
    assert_validation_default_gas(EthereumHardfork::Amsterdam, 30_000_000).await
}

#[reth_concurrency::test]
async fn test_simulate_v1_validation_omitted_gas_uses_remaining_state_gas_amsterdam(
) -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Amsterdam).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let contract = Address::with_last_byte(0x42);
    let call =
        TransactionRequest::default().to(contract).max_fee_per_gas(0).max_priority_fee_per_gas(0);
    let sim_block = SimBlock::default()
        .with_block_overrides(BlockOverrides {
            gas_limit: Some(30_000_000),
            base_fee: Some(U256::ZERO),
            ..Default::default()
        })
        .with_state_overrides(StateOverride::from_iter([(
            contract,
            AccountOverride::default().with_code(bytes!("0x00")),
        )]))
        .call(call.clone().gas_limit(100_000))
        .call(call);
    let payload =
        SimulatePayload::default().with_validation().with_full_transactions().extend(sim_block);

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert!(result[0].calls.iter().all(|call| call.status));
    assert!(result[0].calls[0].gas_used > 0);
    let txs = result[0].inner.transactions.as_transactions().expect("expected full transactions");
    assert_eq!(txs[1].gas_limit(), 30_000_000);

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_execution_gas_cap_amsterdam() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Amsterdam).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let contract = Address::with_last_byte(0x42);
    let sim_block = SimBlock::default()
        .with_block_overrides(BlockOverrides {
            gas_limit: Some(30_000_000),
            base_fee: Some(U256::ZERO),
            ..Default::default()
        })
        .with_state_overrides(StateOverride::from_iter([(
            contract,
            // Return the remaining gas using GAS.
            AccountOverride::default().with_code(bytes!("0x5a5f5260205ff3")),
        )]))
        .call(
            TransactionRequest::default()
                .to(contract)
                .max_fee_per_gas(0)
                .max_priority_fee_per_gas(0),
        );

    for validation in [false, true] {
        let mut payload = SimulatePayload::default().extend(sim_block.clone());
        payload.validation = validation;

        let result: Vec<SimulatedBlock> =
            provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

        assert!(result[0].calls[0].status);
        let gas = U256::from_be_slice(&result[0].calls[0].return_data);
        assert_eq!(gas > U256::from(MAX_TX_GAS_LIMIT_OSAKA), !validation);
    }

    Ok(())
}

/// The EIP-8037 total transaction gas cap of `2^32 - 1` applies in neither simulate mode.
#[reth_concurrency::test]
async fn test_simulate_v1_total_gas_cap_amsterdam() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Amsterdam)
        .with_rpc_modifier(|mut rpc| {
            rpc.rpc_gas_cap = u64::MAX;
            rpc
        })
        .build_single()
        .await?;
    let provider = node.rpc_provider();

    let contract = Address::with_last_byte(0x42);
    let sim_block = SimBlock::default()
        .with_block_overrides(BlockOverrides {
            gas_limit: Some(1 << 33),
            base_fee: Some(U256::ZERO),
            ..Default::default()
        })
        .with_state_overrides(StateOverride::from_iter([(
            contract,
            // Return the remaining gas using GAS.
            AccountOverride::default().with_code(bytes!("0x5a5f5260205ff3")),
        )]))
        .call(
            TransactionRequest::default()
                .to(contract)
                .gas_limit(1 << 32)
                .max_fee_per_gas(0)
                .max_priority_fee_per_gas(0),
        );

    for validation in [false, true] {
        let mut payload = SimulatePayload::default().extend(sim_block.clone());
        payload.validation = validation;

        let result: Vec<SimulatedBlock> =
            provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

        assert!(result[0].calls[0].status, "validation: {validation}");
        let gas = U256::from_be_slice(&result[0].calls[0].return_data);
        assert_eq!(gas > U256::from(MAX_TX_GAS_LIMIT_OSAKA), !validation);
    }

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_blockhash_reads_prior_simulated_block() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let contract = Address::with_last_byte(0x42);
    let mut state_overrides = StateOverride::default();
    state_overrides.insert(
        contract,
        AccountOverride::default().with_code(bytes!("0x6004354303405f5260205ff3")),
    );
    let input =
        bytes!("0xee82ac5e000000000000000000000000000000000000000000000000000000000000000f").into();

    let payload = SimulatePayload::default().extend(SimBlock::default()).extend(
        SimBlock::default()
            .with_block_overrides(BlockOverrides {
                number: Some(U256::from(16)),
                ..Default::default()
            })
            .with_state_overrides(state_overrides)
            .call(TransactionRequest::default().to(contract).input(input)),
    );

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert_eq!(result.len(), 16);
    assert_eq!(result[15].calls.len(), 1);
    assert!(result[15].calls[0].status);
    assert_eq!(result[15].calls[0].return_data.as_ref(), result[0].inner.header.hash.as_slice());

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_applies_withdrawals_override() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    // The first simulated block moves to Shanghai on top of the pre-Shanghai genesis.
    let shanghai_time = 100;
    let chain_spec = Arc::new(
        test_chain_spec_builder()
            .paris_activated()
            .with_fork(EthereumHardfork::Shanghai, ForkCondition::Timestamp(shanghai_time))
            .build(),
    );
    let (node, _) = EthereumNode::test_setup(1, chain_spec).build_single().await?;
    let provider = node.rpc_provider();

    let recipient = address!("0x00000000000000000000000000000000000000aa");
    let withdrawals = Withdrawals::new(vec![Withdrawal {
        index: 0,
        validator_index: 1,
        address: recipient,
        amount: 3,
    }]);
    // Returns `BALANCE(recipient)`.
    let balance_of = Address::with_last_byte(0xc3);
    let payload = SimulatePayload::default()
        .extend(SimBlock::default().with_block_overrides(BlockOverrides {
            time: Some(shanghai_time),
            withdrawals: Some(withdrawals.clone()),
            ..Default::default()
        }))
        .extend(
            SimBlock::default()
                .with_state_overrides(StateOverride::from_iter([(
                    balance_of,
                    AccountOverride::default().with_code(bytes!(
                        "0x7300000000000000000000000000000000000000aa315f5260205ff3"
                    )),
                )]))
                .call(TransactionRequest::default().to(balance_of)),
        );

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert_eq!(result.len(), 2);
    assert_eq!(result[0].inner.withdrawals, Some(withdrawals));
    assert_eq!(result[1].inner.withdrawals, Some(Withdrawals::default()));
    // Withdrawal amounts are in gwei.
    assert_eq!(U256::from_be_slice(&result[1].calls[0].return_data), U256::from(3 * GWEI_TO_WEI));

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_withdrawals_limit() -> eyre::Result<()> {
    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Shanghai).build_single().await?;
    let provider = node.rpc_provider();

    for count in [16, 17] {
        let withdrawals = Withdrawals::new(
            (0..count)
                .map(|index| Withdrawal {
                    index,
                    validator_index: index,
                    address: Address::with_last_byte(0xaa),
                    amount: 1,
                })
                .collect(),
        );
        let mut payload = SimulatePayload::<TransactionRequest>::default().extend(
            SimBlock::default().with_block_overrides(BlockOverrides {
                withdrawals: Some(withdrawals.clone()),
                ..Default::default()
            }),
        );
        for validation in [false, true] {
            payload.validation = validation;
            let result = provider
                .raw_request::<_, Vec<SimulatedBlock>>(
                    "eth_simulateV1".into(),
                    (&payload, "latest"),
                )
                .await;
            if count == 16 {
                assert_eq!(result?[0].inner.withdrawals.as_ref(), Some(&withdrawals));
            } else {
                let err = result.unwrap_err();
                let err = err.as_error_resp().expect("expected JSON-RPC error response");
                assert_eq!(err.code, -32602);
                assert_eq!(err.message, "withdrawals count 17 exceeds limit 16");
            }
        }
    }

    Ok(())
}

/// `eth_simulateV1` uses base fee overrides that a block can hold and rejects larger ones.
#[reth_concurrency::test]
async fn test_simulate_v1_base_fee_override_bounds() -> eyre::Result<()> {
    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider();

    // Returns the base fee.
    let base_fee = Address::with_last_byte(0x42);
    let block = |fee: U256| {
        SimBlock::default()
            .with_state_overrides(StateOverride::from_iter([(
                base_fee,
                AccountOverride::default().with_code(bytes!("485f5260205ff3")),
            )]))
            .with_block_overrides(BlockOverrides { base_fee: Some(fee), ..Default::default() })
            .call(TransactionRequest::default().to(base_fee))
    };

    let max = U256::from(u64::MAX);
    let payload = SimulatePayload::default().extend(block(max));
    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;
    assert_eq!(result[0].inner.header.base_fee_per_gas, Some(u64::MAX));
    assert!(result[0].calls[0].status);
    assert_eq!(U256::from_be_slice(&result[0].calls[0].return_data), max);

    let mut payload = SimulatePayload::default().extend(block(max + U256::ONE));
    for validation in [false, true] {
        payload.validation = validation;
        let err = provider
            .raw_request::<_, Vec<SimulatedBlock>>("eth_simulateV1".into(), (&payload, "latest"))
            .await
            .unwrap_err();
        let err = err.as_error_resp().expect("expected JSON-RPC error response");
        assert_eq!(err.code, -32602);
        assert_eq!(err.message, "baseFeePerGas override exceeds u64::MAX");
    }

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_explicit_gas_over_remaining_block_gas_errors() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let sim_block = SimBlock::default()
        .with_block_overrides(BlockOverrides { gas_limit: Some(50_000), ..Default::default() })
        .call(TransactionRequest::default().to(Address::ZERO))
        .call(TransactionRequest::default().to(Address::ZERO).gas_limit(30_000));
    let payload = SimulatePayload::default().extend(sim_block);

    let err = provider
        .raw_request::<_, Vec<SimulatedBlock>>("eth_simulateV1".into(), (&payload, "latest"))
        .await
        .unwrap_err();
    let err = err.as_error_resp().expect("expected JSON-RPC error response");

    assert_eq!(err.code, -38015);
    assert_eq!(err.message, "Block gas limit exceeded by the block's transactions");

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_validation_error_codes() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let from = address!("0xc000000000000000000000000000000000000000");
    let tx = || {
        TransactionRequest::default()
            .from(from)
            .to(Address::ZERO)
            .max_fee_per_gas(1_000_000_000)
            .max_priority_fee_per_gas(0)
            .nonce(5)
    };
    let state_overrides = || {
        StateOverridesBuilder::default()
            .with_balance(from, U256::from(u64::MAX))
            .with_nonce(from, 5)
            .build()
    };

    let cases = [
        ("nonce too low", tx().nonce(4), -38010, "nonce too low: next nonce 5, tx nonce 4"),
        ("nonce too high", tx().nonce(6), -38011, "nonce too high"),
        (
            "intrinsic gas too low",
            tx().gas_limit(20_000),
            -38013,
            "intrinsic gas too low: have 20000, want 21000",
        ),
        (
            "base fee too low",
            tx().max_fee_per_gas(1),
            -38012,
            "max fee per gas less than block base fee",
        ),
        (
            "default blob fee too low",
            TransactionRequest { blob_versioned_hashes: Some(vec![BLOB_HASH]), ..tx() },
            -32003,
            "max fee per blob gas less than block blob gas fee",
        ),
        (
            "insufficient funds",
            tx().gas_limit(21_000).value(U256::from(u64::MAX)),
            -38014,
            "insufficient funds for gas * price + value: have 18446744073709551615 want 18446765073709551615",
        ),
    ];

    for (name, tx, code, message) in cases {
        let sim_block = SimBlock::default()
            .with_block_overrides(BlockOverrides {
                base_fee: Some(U256::from(1_000_000)),
                ..Default::default()
            })
            .with_state_overrides(state_overrides())
            .call(tx);
        let payload = SimulatePayload::default().with_validation().extend(sim_block);

        let err = provider
            .raw_request::<_, Vec<SimulatedBlock>>("eth_simulateV1".into(), (&payload, "latest"))
            .await
            .map(drop)
            .expect_err(name);
        let err = err.as_error_resp().expect("expected JSON-RPC error response");

        assert_eq!(err.code, code, "{name}: {err:?}");
        assert_eq!(err.message, message, "{name}");
    }

    Ok(())
}

/// Tests that `eth_simulateV1` handles a transaction with `maxFeePerBlobGas` set but no
/// `blob_versioned_hashes` or sidecar. The transaction should be treated as EIP-1559, not
/// EIP-4844.
///
/// Reproduces <https://github.com/paradigmxyz/reth/issues/21809>
#[reth_concurrency::test]
async fn test_simulate_v1_with_max_fee_per_blob_gas_only() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (mut node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let _ = provider.send_transaction(TransactionRequest::default().to(Address::ZERO)).await?;
    node.advance_block().await?;

    let from = address!("0xc000000000000000000000000000000000000000");
    let to = address!("0xc100000000000000000000000000000000000000");

    let tx = TransactionRequest::default()
        .from(from)
        .to(to)
        .gas_limit(0x52080)
        .max_fee_per_gas(0)
        .max_priority_fee_per_gas(0)
        .max_fee_per_blob_gas(0)
        .value(U256::ZERO)
        .nonce(0)
        .input(Default::default());

    let state_overrides =
        StateOverridesBuilder::default().with_balance(from, U256::from(0x334500u64)).build();

    let sim_block = SimBlock::default()
        .with_block_overrides(BlockOverrides { base_fee: Some(U256::ZERO), ..Default::default() })
        .with_state_overrides(state_overrides)
        .call(tx);

    let payload = SimulatePayload::default().with_validation().extend(sim_block);

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert_eq!(result.len(), 1, "expected exactly 1 simulated block");
    assert_eq!(result[0].calls.len(), 1, "expected exactly 1 call result");
    let call = &result[0].calls[0];
    assert!(call.status, "expected call to succeed");
    assert!(call.error.is_none(), "expected no error");
    assert_eq!(call.max_used_gas, Some(call.gas_used), "expected maxUsedGas in call result");

    Ok(())
}

/// Tests that `eth_simulateV1` defaults a missing `maxFeePerBlobGas` to 0 for a blob call.
///
/// Reproduces <https://github.com/paradigmxyz/reth/issues/28631>
#[reth_concurrency::test]
async fn test_simulate_v1_blob_call_without_max_fee_per_blob_gas() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) = EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider();

    let from = address!("0xc000000000000000000000000000000000000000");
    let to = address!("0xc100000000000000000000000000000000000000");
    let tx = TransactionRequest {
        blob_versioned_hashes: Some(vec![BLOB_HASH]),
        ..TransactionRequest::default().from(from).to(to)
    };
    let state_overrides = StateOverride::from_iter([
        (from, AccountOverride::default().with_balance(U256::from(u64::MAX))),
        // ORIGIN BALANCE PUSH0 MSTORE PUSH1 0x20 PUSH0 RETURN
        (to, AccountOverride::default().with_code(bytes!("0x32315f5260205ff3"))),
    ]);
    let block = SimBlock::default().with_state_overrides(state_overrides).call(tx);
    let payload = SimulatePayload::default().with_full_transactions().extend(block);

    let result: Vec<SimulatedBlock> =
        provider.raw_request("eth_simulateV1".into(), (&payload, "latest")).await?;

    assert!(result[0].calls[0].status);
    let tx = &result[0].inner.transactions.as_transactions().unwrap()[0];
    assert!(tx.inner.is_eip4844());
    assert_eq!(tx.max_fee_per_blob_gas(), Some(0));
    // No blob fee is charged.
    assert_eq!(U256::from_be_slice(&result[0].calls[0].return_data), U256::from(u64::MAX));

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_too_many_blocks_error() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, wallet) =
        EthereumNode::test_setup_for(EthereumHardfork::Cancun).build_single().await?;
    let provider = node.rpc_provider_with_wallet(wallet.signer(0));

    let payload: SimulatePayload<TransactionRequest> =
        (0..257).fold(SimulatePayload::default(), |payload, _| payload.extend(SimBlock::default()));

    let err = provider
        .raw_request::<_, Vec<SimulatedBlock>>("eth_simulateV1".into(), (&payload, "latest"))
        .await
        .unwrap_err();
    let err = err.as_error_resp().expect("expected JSON-RPC error response");

    assert_eq!(err.code, -38026);
    assert_eq!(err.message, "too many blocks");

    Ok(())
}

#[reth_concurrency::test]
async fn test_simulate_v1_sender_at_max_nonce_errors() -> eyre::Result<()> {
    reth_tracing::init_test_tracing();

    let (node, _) =
        EthereumNode::test_setup_for(EthereumHardfork::Amsterdam).build_single().await?;
    let provider = node.rpc_provider();

    let from = address!("0xc000000000000000000000000000000000000000");
    let to = address!("0xc100000000000000000000000000000000000000");
    let sim_block = SimBlock::default()
        .with_state_overrides(StateOverride::from_iter([(
            from,
            AccountOverride::default().with_nonce(u64::MAX),
        )]))
        .call(TransactionRequest::default().from(from).to(to));

    for validation in [false, true] {
        let mut payload = SimulatePayload::default().extend(sim_block.clone());
        payload.validation = validation;

        let err = provider
            .raw_request::<_, Vec<SimulatedBlock>>("eth_simulateV1".into(), (&payload, "latest"))
            .await
            .unwrap_err();
        let err = err.as_error_resp().expect("expected JSON-RPC error response");

        assert_eq!(err.code, -32603);
        assert_eq!(err.message, "nonce has max value");
        assert!(err.data.is_none());
    }

    Ok(())
}
