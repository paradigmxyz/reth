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
    use alloy_eips::eip7702::Authorization;
    use alloy_network::TransactionBuilder;
    use alloy_primitives::{Address, Log, Signature, B256, U256};
    use alloy_rpc_types_eth::{BlockTransactionsKind, TransactionRequest};
    use evm2::{
        evm::EmptyDB,
        interpreter::{op, InstrStop},
        BaseEvmTypes, Inspector, TxResult,
    };
    use evm2_inspectors::transfer::TransferInspector;
    use jsonrpsee_types::error::INVALID_PARAMS_CODE;
    use reth_chainspec::MAINNET;
    use reth_ethereum_primitives::{Block, BlockBody, TransactionSigned};
    use reth_evm::{execute::BlockBuilder, ConfigureEvm, NextBlockEnvAttributes};
    use reth_evm_ethereum::EthEvmEnv;
    use reth_primitives_traits::{RecoveredBlock, SealedHeader};
    use reth_rpc_convert::RpcConvert;
    use reth_rpc_eth_api::helpers::pending_block::BuildPendingEnv;
    use reth_rpc_eth_types::{
        simulate::{build_simulated_block, execute_transactions, resolve_transaction},
        EthApiError,
    };
    use reth_storage_api::noop::NoopProvider;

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
    fn test_resolve_transaction_rejects_conflicting_lists() {
        let converter = EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone()));
        let mut db = EmptyDB::default();
        let authorization =
            Authorization { chain_id: U256::ZERO, address: Address::ZERO, nonce: 0 }
                .into_signed(Signature::test_signature());
        let mut request = TransactionRequest::default().to(Address::ZERO);
        let lists = [(vec![], vec![]), (vec![authorization], vec![B256::repeat_byte(1)])];
        let message = "authorizationList conflicts with blobVersionedHashes";
        for (authorizations, hashes) in lists {
            request.authorization_list = Some(authorizations);
            request.blob_versioned_hashes = Some(hashes);
            let result =
                resolve_transaction(request.clone(), 21_000, 0, 1, false, &mut db, &converter);
            let error = result.unwrap_err().into_rpc_err();
            assert_eq!((error.code(), error.message()), (INVALID_PARAMS_CODE, message));
        }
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

    // On chains with atomic batches the transfer tracer can hold logs that the EVM rolled back.
    #[reth_concurrency::test]
    fn test_failed_call_ignores_tracer_logs() {
        let evm_config = EthEvmConfig::new(MAINNET.clone());
        let parent =
            SealedHeader::seal_slow(Header { gas_limit: 30_000_000, ..Default::default() });
        let attributes = NextBlockEnvAttributes::build_pending_env(&parent, None);
        let mut builder =
            evm_config.builder_for_next_block(EmptyDB::default(), &parent, attributes).unwrap();
        let mut inspector = TransferInspector::new(false).with_logs(true);
        Inspector::<BaseEvmTypes>::log(&mut inspector, &Log::default(), builder.evm_mut());
        builder.evm_mut().set_inspector(inspector);

        let (_, results) = execute_transactions(
            builder,
            NoopProvider::default(),
            vec![TransactionRequest::default().gas_price(0).with_deploy_code([op::INVALID])],
            &mut None,
            1,
            None,
            &EthRpcConverter::new(EthReceiptConverter::new(MAINNET.clone())),
            |_, _| Ok(None),
        )
        .unwrap();

        assert!(!results[0].status);
        assert_eq!(results[0].logs, []);
    }
}
