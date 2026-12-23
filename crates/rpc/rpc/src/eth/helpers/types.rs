//! L1 `eth` API types.

use alloy_network::Ethereum;
use reth_evm_ethereum::EthEvmConfig;
use reth_rpc_convert::RpcConverter;
use reth_rpc_eth_types::receipt::EthReceiptConverter;

/// An [`RpcConverter`] with its generics set to Ethereum specific.
pub type EthRpcConverter<ChainSpec> =
    RpcConverter<Ethereum, EthEvmConfig, EthReceiptConverter<ChainSpec>>;

//tests for simulate
#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Header, Transaction, TxLegacy, TxType};
    use alloy_primitives::{Address, Bytes, Log, Signature, B256, U256};
    use alloy_rpc_types_eth::{BlockTransactionsKind, TransactionRequest};
    use evm2::{
        ethereum::TxEnvelope,
        evm::{AccountInfo, EmptyDB, InMemoryDB},
        interpreter::{Host, InstrStop, Message},
        registry::{handler, HandlerResult, TxRegistry, TxRequest},
        BaseEvmTypes, SpecId, TxResult,
    };
    use evm2_inspectors::transfer::{TransferInspector, TRANSFER_LOG_EMITTER};
    use reth_chainspec::MAINNET;
    use reth_ethereum_primitives::{Block, BlockBody, TransactionSigned};
    use reth_evm::{ConfigureEvm, NextBlockEnvAttributes};
    use reth_evm_ethereum::{factory::EvmFactory, EthEvmEnv};
    use reth_primitives_traits::{RecoveredBlock, SealedHeader};
    use reth_rpc_convert::RpcConvert;
    use reth_rpc_eth_types::{
        simulate::{build_simulated_block, execute_transactions, resolve_transaction},
        EthApiError,
    };
    use reth_storage_api::noop::NoopProvider;

    const FEE_TOKEN: Address = Address::repeat_byte(0xfe);

    // Runs every legacy transaction as an atomic batch.
    #[derive(Debug, Clone)]
    struct BatchEvmFactory;

    impl EvmFactory for BatchEvmFactory {
        type Types = BaseEvmTypes;
        type SpecId = SpecId;

        fn spec_id(&self, spec: SpecId) -> SpecId {
            spec
        }

        fn tx_registry(&self, _spec: SpecId) -> TxRegistry<BaseEvmTypes, TxResult<BaseEvmTypes>> {
            TxRegistry::new().with_handler(
                0,
                TxEnvelope::as_legacy,
                handler(|_: &mut TxRequest<'_, '_, _, _>| Ok(()), execute_batch),
            )
        }
    }

    // Logs a fee, then sends 1 wei twice and rolls both transfers back if one fails.
    fn execute_batch(
        req: TxRequest<'_, '_, BaseEvmTypes, TxLegacy>,
        _prepared: (),
    ) -> HandlerResult<TxResult<BaseEvmTypes>> {
        let host = req.host;
        host.log(Log::new_unchecked(FEE_TOKEN, vec![], Bytes::new()));
        let checkpoint = host.state().checkpoint();
        for _ in 0..2 {
            let mut message = Message::<BaseEvmTypes> {
                caller: req.tx.signer(),
                destination: Address::with_last_byte(0xaa),
                value: U256::ONE,
                ..Default::default()
            };
            let result = host.execute_message(&mut message)?;
            if !result.is_success() {
                let features = host.version().features;
                host.state_mut().rollback(checkpoint, features);
                return Ok(TxResult::<BaseEvmTypes> { stop: result.stop, ..Default::default() })
            }
        }
        Ok(TxResult::<BaseEvmTypes> { status: true, ..Default::default() })
    }

    #[test]
    fn test_resolve_transaction_empty_request() {
        let builder = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));
        let mut db = EmptyDB::default();
        let tx = TransactionRequest::default();
        let result = resolve_transaction(tx, 21000, 0, 1, false, &mut db, &builder).unwrap();

        // For an empty request, we should get a valid transaction with defaults
        let tx = result.into_inner();
        assert_eq!(tx.max_fee_per_gas(), 0);
        assert_eq!(tx.max_priority_fee_per_gas(), Some(0));
        assert_eq!(tx.gas_price(), None);
    }

    #[test]
    fn test_resolve_transaction_legacy() {
        let mut db = EmptyDB::default();
        let builder = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));

        let tx = TransactionRequest { gas_price: Some(100), ..Default::default() };

        let tx = resolve_transaction(tx, 21000, 0, 1, false, &mut db, &builder).unwrap();

        assert_eq!(tx.tx_type(), TxType::Legacy);

        let tx = tx.into_inner();
        assert_eq!(tx.gas_price(), Some(100));
        assert_eq!(tx.max_priority_fee_per_gas(), None);
    }

    #[test]
    fn test_resolve_transaction_partial_eip1559() {
        let mut db = EmptyDB::default();
        let rpc_converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));

        let tx = TransactionRequest {
            max_fee_per_gas: Some(200),
            max_priority_fee_per_gas: Some(10),
            ..Default::default()
        };

        let result = resolve_transaction(tx, 21000, 0, 1, false, &mut db, &rpc_converter).unwrap();

        assert_eq!(result.tx_type(), TxType::Eip1559);
        let tx = result.into_inner();
        assert_eq!(tx.max_fee_per_gas(), 200);
        assert_eq!(tx.max_priority_fee_per_gas(), Some(10));
        assert_eq!(tx.gas_price(), None);
    }

    #[test]
    fn test_resolve_transaction_conflicting_fee_fields() {
        let mut db = EmptyDB::default();
        let rpc_converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));

        for tx in [
            TransactionRequest {
                gas_price: Some(1),
                max_fee_per_gas: Some(2),
                ..Default::default()
            },
            TransactionRequest {
                gas_price: Some(1),
                max_priority_fee_per_gas: Some(2),
                ..Default::default()
            },
        ] {
            let err =
                resolve_transaction(tx, 21000, 0, 1, false, &mut db, &rpc_converter).unwrap_err();
            assert!(matches!(err, EthApiError::ConflictingFeeFieldsInRequest), "{err:?}");
        }
    }

    #[test]
    fn test_resolve_transaction_gas_price_sets_typed_fee_caps() {
        let mut db = EmptyDB::default();
        let rpc_converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));

        let request = TransactionRequest {
            to: Some(Address::repeat_byte(0xaa).into()),
            gas_price: Some(7),
            ..Default::default()
        };

        for (request, tx_type) in [
            (
                TransactionRequest { authorization_list: Some(vec![]), ..request.clone() },
                TxType::Eip7702,
            ),
            (
                TransactionRequest {
                    max_fee_per_blob_gas: Some(1),
                    blob_versioned_hashes: Some(vec![B256::repeat_byte(1)]),
                    ..request
                },
                TxType::Eip4844,
            ),
        ] {
            let result =
                resolve_transaction(request, 21000, 0, 1, false, &mut db, &rpc_converter).unwrap();

            assert_eq!(result.tx_type(), tx_type);
            assert_eq!(result.max_fee_per_gas(), 7);
            assert_eq!(result.max_priority_fee_per_gas(), Some(7));
        }
    }

    #[test]
    fn test_resolve_transaction_wraps_max_nonce_when_nonce_check_disabled() {
        let mut db = EmptyDB::default();
        let rpc_converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));

        let tx = TransactionRequest { nonce: Some(u64::MAX), ..Default::default() };

        let result = resolve_transaction(tx, 21000, 0, 1, true, &mut db, &rpc_converter).unwrap();

        assert_eq!(result.nonce(), 0);
    }

    #[test]
    fn test_typed_request_fee_defaults() {
        let converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));
        // Default blob fee caps must retain values beyond u64 without truncation.
        for blob_fee in [u128::from(u64::MAX), u128::from(u64::MAX) + 1, u128::MAX] {
            let mut env = EthEvmEnv::default();
            env.block.blob_basefee = U256::from(blob_fee);
            env.block.basefee = U256::from(30);
            let request = TransactionRequest {
                to: Some(Address::repeat_byte(0xaa).into()),
                blob_versioned_hashes: Some(vec![B256::repeat_byte(1)]),
                gas_price: Some(100),
                ..Default::default()
            };

            let tx = converter.tx_env(request.clone(), &env).unwrap();

            assert_eq!(tx.max_fee_per_blob_gas(), Some(blob_fee));
            // Flat gasPrice must not be reduced to the base fee for a blob request.
            assert_eq!(tx.effective_gas_price(Some(30)), 100);

            // An authorization list selects EIP-7702, which must preserve the same flat price.
            let request = TransactionRequest {
                authorization_list: Some(vec![]),
                blob_versioned_hashes: None,
                ..request
            };
            let tx = converter.tx_env(request.clone(), &env).unwrap();
            assert_eq!(tx.effective_gas_price(Some(30)), 100);

            // An explicit zero priority fee still opts into base-fee pricing.
            let request = TransactionRequest {
                gas_price: None,
                max_fee_per_gas: Some(100),
                max_priority_fee_per_gas: Some(0),
                ..request
            };
            let tx = converter.tx_env(request, &env).unwrap();
            assert_eq!(tx.effective_gas_price(Some(30)), 30);
        }
    }

    // Ethereum drops all logs of a failed transaction, but other chains can keep some in the
    // receipt, such as the transfer of a fee paid in a token.
    #[test]
    fn test_simulated_block_keeps_logs_of_failed_calls() {
        let converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));
        let tx = TransactionSigned::new_unhashed(
            TxLegacy::default().into(),
            Signature::test_signature(),
        );
        let block = Block {
            body: BlockBody { transactions: vec![tx; 4], ..Default::default() },
            ..Default::default()
        };
        let block = RecoveredBlock::new_unhashed(block, vec![Address::ZERO; 4]);
        let results = [
            (false, InstrStop::Revert, 2),
            (true, InstrStop::Stop, 1),
            (false, InstrStop::OutOfGas, 1),
            (true, InstrStop::Stop, 1),
        ]
        .map(|(status, stop, logs)| TxResult::<BaseEvmTypes> {
            status,
            stop,
            logs: vec![Log::default(); logs],
            ..Default::default()
        });

        let simulated = build_simulated_block::<EthApiError, _, BaseEvmTypes>(
            block,
            results.to_vec(),
            BlockTransactionsKind::Hashes,
            &converter,
        )
        .unwrap();

        let calls: Vec<_> = simulated
            .calls
            .iter()
            .map(|call| {
                let indices: Vec<_> = call.logs.iter().filter_map(|log| log.log_index).collect();
                (call.status, call.error.is_some(), indices)
            })
            .collect();
        assert_eq!(
            calls,
            [
                (false, true, vec![0, 1]),
                (true, false, vec![2]),
                (false, true, vec![3]),
                (true, false, vec![4]),
            ]
        );
    }

    // The transfer tracer keeps the logs of a batch's succeeded calls when a later call fails.
    #[reth_concurrency::test]
    fn test_traced_failed_batch_keeps_receipt_logs() {
        let sender = Address::with_last_byte(1);
        let converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));
        let evm_config = EthEvmConfig::new_with_evm_factory(MAINNET.clone(), BatchEvmFactory);
        let parent = SealedHeader::seal_slow(Header::default());
        let attributes = NextBlockEnvAttributes {
            timestamp: 1,
            suggested_fee_recipient: Address::ZERO,
            prev_randao: B256::ZERO,
            gas_limit: 30_000_000,
            parent_beacon_block_root: None,
            withdrawals: None,
            extra_data: Bytes::new(),
            slot_number: None,
        };

        // With a balance of 1 wei the second transfer of the batch fails.
        for (balance, status, emitters) in [
            (2, true, vec![FEE_TOKEN, TRANSFER_LOG_EMITTER, TRANSFER_LOG_EMITTER]),
            (1, false, vec![FEE_TOKEN]),
        ] {
            let mut db = InMemoryDB::default();
            db.insert_account_info(
                &sender,
                AccountInfo { balance: U256::from(balance), ..Default::default() },
            );
            let evm_env = evm_config.next_evm_env(&parent, &attributes).unwrap();
            let ctx = evm_config.context_for_next_block(&parent, attributes.clone()).unwrap();
            let mut evm = evm_config.evm_with_env(db, evm_env.clone());
            evm.set_inspector(TransferInspector::new(false).with_logs(true));

            let (outcome, results) = execute_transactions(
                evm_config.create_block_builder(evm, evm_env, &parent, ctx),
                NoopProvider::default(),
                vec![TransactionRequest::default().from(sender).to(sender).gas_price(0).nonce(0)],
                &mut None,
                1,
                None,
                &converter,
                |_, _| Ok(None),
            )
            .unwrap();

            assert_eq!(results[0].status, status);
            assert_eq!(results[0].logs.iter().map(|log| log.address).collect::<Vec<_>>(), emitters);
            // Receipts never include the synthetic transfer logs.
            let receipt_logs = &outcome.execution_result.receipts[0].logs;
            assert_eq!(receipt_logs.iter().map(|log| log.address).collect::<Vec<_>>(), [FEE_TOKEN]);
        }
    }
}
