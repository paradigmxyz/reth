//! Contains RPC handler implementations specific to transactions

use crate::EthApi;
use alloy_consensus::BlobTransactionValidationError;
use alloy_eips::{eip7594::BlobTransactionSidecarVariant, BlockId, Typed2718};
use alloy_primitives::{hex, B256};
use reth_chainspec::{ChainSpecProvider, EthereumHardforks};
use reth_primitives_traits::{AlloyBlockHeader, WithEncoded};
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_api::{
    helpers::{spec::SignersForRpc, EthTransactions, LoadTransaction},
    FromEvmError, RpcNodeCore,
};
use reth_rpc_eth_types::{error::RpcPoolError, EthApiError};
use reth_storage_api::BlockReaderIdExt;
use reth_transaction_pool::{
    error::Eip4844PoolTransactionError, AddedTransactionOutcome, EthBlobTransactionSidecar,
    EthPoolTransaction, PoolTransaction, PoolTx,
};

impl<N, Rpc> EthTransactions for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    EthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError>,
{
    #[inline]
    fn signers(&self) -> &SignersForRpc<Self::Provider, Self::NetworkTypes> {
        self.inner.signers()
    }

    async fn send_pool_transaction(
        &self,
        origin: reth_transaction_pool::TransactionOrigin,
        tx: WithEncoded<PoolTx<Self::Pool>>,
    ) -> Result<B256, Self::Error> {
        let (tx, mut pool_transaction) = tx.split();

        // Optionally convert legacy blob sidecars to EIP-7594 format when Osaka is active
        // This is opt-in via --rpc.force-blob-sidecar-upcasting
        if self.inner.force_blob_sidecar_upcasting() && pool_transaction.is_eip4844() {
            let EthBlobTransactionSidecar::Present(sidecar) = pool_transaction.take_blob() else {
                return Err(EthApiError::PoolError(RpcPoolError::Eip4844(
                    Eip4844PoolTransactionError::MissingEip4844BlobSidecar,
                )));
            };
            let sidecar = sidecar.into_sidecar();

            let sidecar = match sidecar {
                BlobTransactionSidecarVariant::Eip4844(sidecar) => {
                    let latest = self
                        .provider()
                        .latest_header()?
                        .ok_or(EthApiError::HeaderNotFound(BlockId::latest()))?;
                    // Convert to EIP-7594 if next block is Osaka
                    if self
                        .provider()
                        .chain_spec()
                        .is_osaka_active_at_timestamp(latest.timestamp().saturating_add(12))
                    {
                        BlobTransactionSidecarVariant::Eip7594(
                            self.blob_sidecar_converter().convert(sidecar).await.ok_or_else(
                                || {
                                    RpcPoolError::Eip4844(
                                        Eip4844PoolTransactionError::InvalidEip4844Blob(
                                            BlobTransactionValidationError::InvalidProof,
                                        ),
                                    )
                                },
                            )?,
                        )
                    } else {
                        BlobTransactionSidecarVariant::Eip4844(sidecar)
                    }
                }
                sidecar => sidecar,
            };

            pool_transaction =
                EthPoolTransaction::try_from_eip4844(pool_transaction.into_consensus(), sidecar)
                    .ok_or_else(|| {
                        RpcPoolError::Eip4844(
                            Eip4844PoolTransactionError::MissingEip4844BlobSidecar,
                        )
                    })?;
        }

        // forward the transaction to the specific endpoint if configured.
        if let Some(client) = self.raw_tx_forwarder() {
            tracing::debug!(target: "rpc::eth", hash = %pool_transaction.hash(), "forwarding raw transaction to forwarder");
            let rlp_hex = hex::encode_prefixed(&tx);

            // broadcast raw transaction to subscribers if there is any.
            self.broadcast_raw_transaction(tx);

            let hash =
                client.request("eth_sendRawTransaction", (rlp_hex,)).await.inspect_err(|err| {
                    tracing::debug!(target: "rpc::eth", %err, hash=% *pool_transaction.hash(), "failed to forward raw transaction");
                }).map_err(EthApiError::other)?;

            // Retain tx in local tx pool after forwarding, for local RPC usage.
            let _ = self.inner.add_pool_transaction(origin, pool_transaction).await;

            return Ok(hash);
        }

        // broadcast raw transaction to subscribers if there is any.
        self.broadcast_raw_transaction(tx);

        let AddedTransactionOutcome { hash, .. } =
            self.inner.add_pool_transaction(origin, pool_transaction).await?;

        Ok(hash)
    }
}

impl<N, Rpc> LoadTransaction for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    EthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError>,
{
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::eth::helpers::{signer::DevSigner, types::EthRpcConverter};
    use alloy_consensus::{BlobTransactionSidecar, Block, Header, Transaction};
    use alloy_eips::{
        eip2718::{Decodable2718, Encodable2718},
        eip4844::{Blob, Bytes48},
    };
    use alloy_primitives::{bytes, map::AddressMap, Address, Bytes, Signature, U256};
    use alloy_rpc_types_eth::request::TransactionRequest;
    use reth_chainspec::{ChainSpec, ChainSpecBuilder, DEV};
    use reth_ethereum_primitives::TransactionSigned;
    use reth_evm::SenderRecoveryCache;
    use reth_evm_ethereum::EthEvmConfig;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::SignedTransaction;
    use reth_provider::{
        test_utils::{ExtendedAccount, MockEthProvider},
        ChainSpecProvider,
    };
    use reth_rpc_eth_api::{helpers::SpawnBlocking, node::RpcNodeCoreAdapter, RpcTxReq};
    use reth_transaction_pool::{
        test_utils::{testing_pool, TestPool, TransactionGenerator},
        PoolPooledTx, TransactionOrigin, TransactionPool,
    };

    /// A sidecar with one zero blob. Its commitment and proof are the point at infinity, so it is
    /// valid without loading the KZG trusted setup.
    fn zero_blob_sidecar() -> BlobTransactionSidecar {
        let mut point_at_infinity = [0; 48];
        point_at_infinity[0] = 0xc0;
        BlobTransactionSidecar::new(
            vec![Blob::default()],
            vec![Bytes48::from(point_at_infinity)],
            vec![Bytes48::from(point_at_infinity)],
        )
    }
    fn mock_eth_api(
        accounts: AddressMap<ExtendedAccount>,
    ) -> EthApi<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        mock_eth_api_with_sync_timeout(accounts, Duration::from_secs(30))
    }

    fn mock_eth_api_with_sync_timeout(
        accounts: AddressMap<ExtendedAccount>,
        send_raw_transaction_sync_timeout: Duration,
    ) -> EthApi<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        mock_eth_api_builder(accounts)
            .send_raw_transaction_sync_timeout(send_raw_transaction_sync_timeout)
            .build()
    }

    fn mock_eth_api_builder(
        accounts: AddressMap<ExtendedAccount>,
    ) -> crate::EthApiBuilder<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        let mock_provider = MockEthProvider::default()
            .with_chain_spec(ChainSpecBuilder::mainnet().cancun_activated().build());
        mock_provider.extend_accounts(accounts);

        let evm_config = EthEvmConfig::new(mock_provider.chain_spec());
        let pool = testing_pool();

        let genesis_header = Header {
            number: 0,
            gas_limit: 30_000_000,
            timestamp: 1,
            excess_blob_gas: Some(0),
            base_fee_per_gas: Some(1000000000),
            blob_gas_used: Some(0),
            ..Default::default()
        };

        let genesis_hash = B256::ZERO;
        mock_provider.add_block(genesis_hash, Block::new(genesis_header, Default::default()));

        EthApi::builder(mock_provider, pool, NoopNetwork::default(), evm_config)
    }

    fn raw_transfer_tx() -> Bytes {
        // https://etherscan.io/tx/0xa694b71e6c128a2ed8e2e0f6770bddbe52e3bb8f10e8472f9a79ab81497a8b5d
        bytes!("02f871018303579880850555633d1b82520894eee27662c2b8eba3cd936a23f039f3189633e4c887ad591c62bdaeb180c080a07ea72c68abfb8fca1bd964f0f99132ed9280261bdca3e549546c0205e800f7d0a05b4ef3039e9c9b9babc179a1878fb825b5aaf5aed2fa8744854150157b08d6f3")
    }

    #[reth_concurrency::test]
    async fn raw_transaction_recovery_shares_sender_cache() {
        let cache = SenderRecoveryCache::new(16);
        let eth_api = mock_eth_api_builder(Default::default())
            .sender_recovery_cache(Some(cache.clone()))
            .build();
        let mut generator = TransactionGenerator::new(rand::rng());

        for (transaction, warm_cache) in [
            (generator.transaction().into_legacy(), false),
            (generator.transaction().nonce(1).into_eip1559(), true),
        ] {
            let raw = Bytes::from(transaction.encoded_2718());
            let hash = *transaction.tx_hash();
            let sender = transaction.try_recover().unwrap();
            assert_eq!(cache.get(&hash), None);
            if warm_cache {
                let recovered =
                    eth_api.recover_raw_transaction::<PoolPooledTx<TestPool>>(&raw).unwrap();
                assert_eq!(recovered.signer(), sender);
                assert_eq!(cache.get(&hash), Some(sender));
            }

            assert_eq!(eth_api.send_raw_transaction(raw.clone()).await.unwrap(), hash);
            assert_eq!(cache.get(&hash), Some(sender));
            let recovered =
                eth_api.recover_raw_transaction::<PoolPooledTx<TestPool>>(&raw).unwrap();
            assert_eq!(recovered.signer(), sender);
            assert_eq!(eth_api.recover_raw_pool_transaction(&raw).unwrap().sender(), sender);
        }
    }

    #[reth_concurrency::test]
    async fn raw_transaction_recovery_uses_pool_overrides() {
        let raw = raw_transfer_tx();
        for enabled in [false, true] {
            let cache = SenderRecoveryCache::new(16);
            let eth_api = mock_eth_api_builder(Default::default())
                .sender_recovery_cache(enabled.then(|| cache.clone()))
                .build();

            // MockTransaction's raw hooks retain the input length instead of its in-memory size.
            for _ in 0..2 {
                let transaction = eth_api.recover_raw_pool_transaction(&raw).unwrap();
                assert_eq!(transaction.encoded_length(), raw.len());
                assert_eq!(cache.get(transaction.hash()), enabled.then_some(transaction.sender()));
            }
        }
    }

    #[reth_concurrency::test]
    async fn raw_transaction_recovery_preserves_errors() {
        let invalid = TransactionSigned::new_unhashed(
            alloy_consensus::TxLegacy::default().into(),
            Signature::new(U256::ZERO, U256::ZERO, false),
        );
        let mut trailing = raw_transfer_tx().to_vec();
        trailing.push(0);

        for enabled in [false, true] {
            let cache = SenderRecoveryCache::new(16);
            let eth_api = mock_eth_api_builder(Default::default())
                .sender_recovery_cache(enabled.then(|| cache.clone()))
                .build();
            let valid = eth_api.recover_raw_pool_transaction(&raw_transfer_tx()).unwrap();
            assert_eq!(cache.get(valid.hash()), enabled.then_some(valid.sender()));
            for (raw, expected) in [
                (vec![], EthApiError::EmptyRawTransactionData),
                (vec![2], EthApiError::FailedToDecodeSignedTransaction),
                (trailing.clone(), EthApiError::FailedToDecodeSignedTransaction),
                (invalid.encoded_2718(), EthApiError::InvalidTransactionSignature),
            ] {
                let err = eth_api.send_raw_transaction(raw.clone().into()).await.unwrap_err();
                assert_eq!(err.to_string(), expected.to_string());
                let err =
                    eth_api.recover_raw_transaction::<PoolPooledTx<TestPool>>(&raw).unwrap_err();
                assert_eq!(err.to_string(), expected.to_string());
            }
            assert!(eth_api.pool().is_empty());
            assert_eq!(cache.get(invalid.tx_hash()), None);
        }
    }

    #[reth_concurrency::test]
    async fn cached_raw_transaction_preserves_blob_sidecar() {
        let cache = SenderRecoveryCache::new(16);
        let provider = MockEthProvider::default();
        let evm_config = EthEvmConfig::new(provider.chain_spec());
        let eth_api = EthApi::builder(
            provider,
            reth_transaction_pool::noop::NoopTransactionPool::default(),
            NoopNetwork::default(),
            evm_config,
        )
        .sender_recovery_cache(Some(cache.clone()))
        .build();
        let sidecar = BlobTransactionSidecarVariant::from(zero_blob_sidecar());
        let transaction = TransactionSigned::new_unhashed(
            alloy_consensus::TxEip4844 {
                blob_versioned_hashes: sidecar.versioned_hashes().collect(),
                ..Default::default()
            }
            .into(),
            Signature::test_signature(),
        );
        let hash = *transaction.tx_hash();
        let sender = transaction.try_recover().unwrap();
        let raw = transaction.try_into_pooled_eip4844(sidecar.clone()).unwrap().encoded_2718();

        for _ in 0..2 {
            let mut recovered = eth_api.recover_raw_pool_transaction(&raw).unwrap();
            assert_eq!(recovered.sender(), sender);
            assert_eq!(cache.get(&hash), Some(sender));
            let EthBlobTransactionSidecar::Present(actual) = recovered.take_blob() else {
                panic!("missing blob sidecar")
            };
            assert_eq!(actual.into_sidecar(), sidecar);
        }
    }

    #[reth_concurrency::test]
    async fn send_raw_transaction() {
        let eth_api = mock_eth_api(Default::default());
        let pool = eth_api.pool();

        let tx_1 = raw_transfer_tx();

        let tx_1_result = eth_api.send_raw_transaction(tx_1).await.unwrap();
        assert_eq!(
            pool.len(),
            1,
            "expect 1 transaction in the pool, but pool size is {}",
            pool.len()
        );

        // https://etherscan.io/tx/0x48816c2f32c29d152b0d86ff706f39869e6c1f01dc2fe59a3c1f9ecf39384694
        let tx_2 = bytes!("02f9043c018202b7843b9aca00850c807d37a08304d21d94ef1c6e67703c7bd7107eed8303fbe6ec2554bf6b881bc16d674ec80000b903c43593564c000000000000000000000000000000000000000000000000000000000000006000000000000000000000000000000000000000000000000000000000000000a00000000000000000000000000000000000000000000000000000000063e2d99f00000000000000000000000000000000000000000000000000000000000000030b000800000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000003000000000000000000000000000000000000000000000000000000000000006000000000000000000000000000000000000000000000000000000000000000c000000000000000000000000000000000000000000000000000000000000001e0000000000000000000000000000000000000000000000000000000000000004000000000000000000000000000000000000000000000000000000000000000020000000000000000000000000000000000000000000000001bc16d674ec80000000000000000000000000000000000000000000000000000000000000000010000000000000000000000000065717fe021ea67801d1088cc80099004b05b64600000000000000000000000000000000000000000000000001bc16d674ec80000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000a00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002bc02aaa39b223fe8d0a0e5c4f27ead9083c756cc20001f4a0b86991c6218b36c1d19d4a2e9eb0ce3606eb480000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000000180000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000009e95fd5965fd1f1a6f0d4600000000000000000000000000000000000000000000000000000000000000a000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000002000000000000000000000000a0b86991c6218b36c1d19d4a2e9eb0ce3606eb48000000000000000000000000428dca9537116148616a5a3e44035af17238fe9dc080a0c6ec1e41f5c0b9511c49b171ad4e04c6bb419c74d99fe9891d74126ec6e4e879a032069a753d7a2cfa158df95421724d24c0e9501593c09905abf3699b4a4405ce");

        let tx_2_result = eth_api.send_raw_transaction(tx_2).await.unwrap();
        assert_eq!(
            pool.len(),
            2,
            "expect 2 transactions in the pool, but pool size is {}",
            pool.len()
        );

        assert!(pool.get(&tx_1_result).is_some(), "tx1 not found in the pool");
        assert!(pool.get(&tx_2_result).is_some(), "tx2 not found in the pool");
        assert_eq!(pool.get(&tx_1_result).unwrap().origin, TransactionOrigin::Local);
        assert_eq!(pool.get(&tx_2_result).unwrap().origin, TransactionOrigin::Local);
    }

    #[reth_concurrency::test]
    async fn send_raw_transaction_sync_uses_request_timeout() {
        let eth_api = mock_eth_api(Default::default());

        let err = eth_api.send_raw_transaction_sync(raw_transfer_tx(), Some(1)).await.unwrap_err();

        assert!(matches!(
            err,
            EthApiError::TransactionConfirmationTimeout { duration, .. }
                if duration == Duration::from_millis(1)
        ));
        assert_eq!(eth_api.pool().len(), 1);
    }

    #[reth_concurrency::test]
    async fn send_raw_transaction_sync_uses_configured_timeout_when_omitted() {
        let eth_api = mock_eth_api_with_sync_timeout(Default::default(), Duration::from_millis(1));

        let err = eth_api.send_raw_transaction_sync(raw_transfer_tx(), None).await.unwrap_err();

        assert!(matches!(
            err,
            EthApiError::TransactionConfirmationTimeout { duration, .. }
                if duration == Duration::from_millis(1)
        ));
        assert_eq!(eth_api.pool().len(), 1);
    }

    #[reth_concurrency::test]
    async fn send_raw_transaction_sync_uses_configured_timeout_when_zero() {
        let eth_api = mock_eth_api_with_sync_timeout(Default::default(), Duration::from_millis(1));

        let err = eth_api.send_raw_transaction_sync(raw_transfer_tx(), Some(0)).await.unwrap_err();

        assert!(matches!(
            err,
            EthApiError::TransactionConfirmationTimeout { duration, .. }
                if duration == Duration::from_millis(1)
        ));
        assert_eq!(eth_api.pool().len(), 1);
    }

    #[reth_concurrency::test]
    async fn send_raw_transaction_sync_caps_request_timeout() {
        let eth_api = mock_eth_api_with_sync_timeout(Default::default(), Duration::from_millis(1));

        let err = eth_api.send_raw_transaction_sync(raw_transfer_tx(), Some(50)).await.unwrap_err();

        assert!(matches!(
            err,
            EthApiError::TransactionConfirmationTimeout { duration, .. }
                if duration == Duration::from_millis(1)
        ));
        assert_eq!(eth_api.pool().len(), 1);
    }

    #[reth_concurrency::test]
    async fn send_transaction_preserves_provided_gas_limit() {
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_eth_api(accounts);
        eth_api.signers().write().extend(signers);

        let provided_gas_limit = 90_000;
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(address.into()),
            gas: Some(provided_gas_limit),
            gas_price: Some(1_000_000_000),
            ..Default::default()
        };

        let hash = eth_api
            .send_transaction_request(tx_req)
            .await
            .expect("send_transaction should succeed");
        let pooled = eth_api.pool().get(&hash).expect("transaction should be in the pool");

        assert_eq!(pooled.transaction.gas_limit(), provided_gas_limit);
    }

    #[reth_concurrency::test]
    async fn send_transaction_fills_missing_fee_fields() {
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_eth_api(accounts);
        eth_api.signers().write().extend(signers);

        // no gas, gasPrice or 1559 fee fields: the node is expected to fill them
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(address.into()),
            value: Some(U256::ONE),
            ..Default::default()
        };

        let hash = eth_api
            .send_transaction_request(tx_req)
            .await
            .expect("send_transaction should fill the missing fee fields");
        let pooled = eth_api.pool().get(&hash).expect("transaction should be in the pool");
        assert!(pooled.transaction.max_fee_per_gas() > 0);
    }

    #[reth_concurrency::test]
    async fn send_transaction_rejects_mismatched_chain_id() {
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_eth_api(accounts);
        eth_api.signers().write().extend(signers);

        // The mock node is mainnet (chain id 1); the caller pins a different chain.
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(address.into()),
            gas: Some(90_000),
            gas_price: Some(1_000_000_000),
            chain_id: Some(999),
            ..Default::default()
        };

        let err = eth_api
            .send_transaction_request(tx_req)
            .await
            .expect_err("a chain id that is not the node's must be rejected, not rewritten");
        assert!(
            err.to_string().contains("chainId does not match node's"),
            "unexpected error: {err}"
        );
        assert!(eth_api.pool().is_empty(), "no transaction should have been submitted");
    }

    #[reth_concurrency::test]
    async fn send_transaction_accepts_matching_chain_id() {
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_eth_api(accounts);
        eth_api.signers().write().extend(signers);

        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(address.into()),
            gas: Some(90_000),
            gas_price: Some(1_000_000_000),
            chain_id: Some(1),
            ..Default::default()
        };

        let hash = eth_api
            .send_transaction_request(tx_req)
            .await
            .expect("a matching chain id must still be accepted");
        let pooled = eth_api.pool().get(&hash).expect("transaction should be in the pool");
        assert_eq!(pooled.transaction.chain_id(), Some(1));
    }

    #[reth_concurrency::test]
    async fn send_transaction_assigns_distinct_nonces_to_concurrent_requests() {
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_eth_api(accounts);
        eth_api.signers().write().extend(signers);

        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(address.into()),
            gas: Some(21_000),
            gas_price: Some(1_000_000_000),
            ..Default::default()
        };

        let hashes = futures::future::try_join_all(
            (0..5).map(|_| eth_api.send_transaction_request(tx_req.clone())),
        )
        .await
        .expect("concurrent requests should each get their own nonce");
        let mut nonces = hashes
            .iter()
            .map(|hash| {
                eth_api.pool().get(hash).expect("transaction should be in the pool").nonce()
            })
            .collect::<Vec<_>>();
        nonces.sort_unstable();
        assert_eq!(nonces, [0, 1, 2, 3, 4]);
    }

    /// `eth_sendTransaction` waits for a blocking IO permit to estimate gas, like
    /// `eth_estimateGas`, but holds none while queued on the signer's nonce lock.
    #[reth_concurrency::test]
    async fn send_transaction_takes_blocking_io_permit() {
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        let nonce_lock = signers[0].nonce_lock().unwrap();
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_eth_api_builder(accounts).max_blocking_io_requests(1).build();
        eth_api.signers().write().extend(signers);

        // No gas limit, so the request runs a gas estimate.
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(address.into()),
            value: Some(U256::ONE),
            ..Default::default()
        };

        // Supply the nonce and fee so the first suspension is the permit. Once admitted,
        // the estimate fails because the value exceeds the balance.
        let unaffordable = TransactionRequest {
            nonce: Some(0),
            gas_price: Some(1_000_000_000),
            value: Some(U256::MAX),
            ..tx_req.clone()
        };
        let permit = eth_api.acquire_owned_blocking_io().await.unwrap();
        let mut rejected = std::pin::pin!(reth_rpc_eth_api::EthApiServer::send_transaction(
            &eth_api,
            unaffordable
        ));
        assert!(futures::poll!(&mut rejected).is_pending());

        drop(permit);
        // The semaphore assigns the released permit to its waiter before waking it.
        assert_eq!(eth_api.blocking_io_task_guard().available_permits(), 0);
        let err = rejected.await.unwrap_err();
        assert_eq!(
            err.message(),
            format!(
                "insufficient funds for gas * price + value: have 10000000000000000000 want {}",
                U256::MAX
            )
        );

        let hash = reth_rpc_eth_api::EthApiServer::send_transaction(&eth_api, tx_req.clone())
            .await
            .unwrap();
        let pooled = eth_api.pool().get(&hash).expect("transaction should be in the pool");
        assert_eq!(pooled.transaction.gas_limit(), 21_000);

        let nonce_guard = nonce_lock.lock().await;
        let mut queued =
            std::pin::pin!(reth_rpc_eth_api::EthApiServer::send_transaction(&eth_api, tx_req));
        assert!(futures::poll!(&mut queued).is_pending());
        assert_eq!(eth_api.blocking_io_task_guard().available_permits(), 1);

        drop(nonce_guard);
        queued.await.unwrap();
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_fills_chain_id() {
        let address = Address::random();
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)), // 10 ETH
        )]);

        let eth_api = mock_eth_api(accounts);

        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            gas: Some(21_000),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        // Should fill with the chain id from provider
        assert!(filled.tx.chain_id().is_some());
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_fills_nonce() {
        let address = Address::random();
        let nonce = 42u64;

        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(nonce, U256::from(1_000_000_000_000_000_000u64)), // 1 ETH
        )]);

        let eth_api = mock_eth_api(accounts);

        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            value: Some(U256::from(1000)),
            gas: Some(21_000),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        assert_eq!(filled.tx.nonce(), nonce);
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_preserves_provided_fields() {
        let address = Address::random();
        let provided_nonce = 100u64;
        let provided_gas_limit = 50_000u64;

        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(42, U256::from(10_000_000_000_000_000_000u64)),
        )]);

        let eth_api = mock_eth_api(accounts);

        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            value: Some(U256::from(1000)),
            nonce: Some(provided_nonce),
            gas: Some(provided_gas_limit),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        // Should preserve the provided nonce and gas limit
        assert_eq!(filled.tx.nonce(), provided_nonce);
        assert_eq!(filled.tx.gas_limit(), provided_gas_limit);
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_estimates_tip_only_request() {
        let address = Address::random();
        let balance = U256::from(100u128) * U256::from(1_000_000_000_000_000_000u128);
        let accounts = AddressMap::from_iter([(address, ExtendedAccount::new(0, balance))]);
        let eth_api = mock_eth_api(accounts);

        // Without a gas limit the request is estimated, which must see the filled fee cap rather
        // than reject the tip as above an omitted, zero cap.
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            max_priority_fee_per_gas: Some(1_000_000_000),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        assert_eq!(filled.tx.gas_limit(), 21_000);
        assert_eq!(filled.tx.max_priority_fee_per_gas(), Some(1_000_000_000));
        assert!(filled.tx.max_fee_per_gas() >= 1_000_000_000);
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_estimates_at_latest_base_fee() {
        let address = Address::random();
        let balance = U256::from(100u128) * U256::from(1_000_000_000_000_000_000u128);
        let accounts = AddressMap::from_iter([(address, ExtendedAccount::new(0, balance))]);
        let eth_api = mock_eth_api(accounts);
        // A full block at base fee 1 gwei, so the pending block's base fee is higher.
        let header = Header {
            number: 1,
            parent_hash: B256::ZERO,
            gas_limit: 30_000_000,
            gas_used: 30_000_000,
            timestamp: 13,
            excess_blob_gas: Some(0),
            base_fee_per_gas: Some(1_000_000_000),
            blob_gas_used: Some(0),
            ..Default::default()
        };
        eth_api.provider().add_block(header.hash_slow(), Block::new(header, Default::default()));

        // A legacy price covering the latest base fee is estimated, not rejected for being below
        // the pending block's.
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            gas_price: Some(1_000_000_000),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        assert_eq!(filled.tx.gas_limit(), 21_000);
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_fills_all_missing_fields() {
        let address = Address::random();

        let balance = U256::from(100u128) * U256::from(1_000_000_000_000_000_000u128);
        let accounts = AddressMap::from_iter([(address, ExtendedAccount::new(5, balance))]);

        let eth_api = mock_eth_api(accounts);

        // Create a simple transfer transaction
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        assert!(filled.tx.is_eip1559());
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_eip4844_blob_fee() {
        let address = Address::random();
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);

        let eth_api = mock_eth_api(accounts);

        // EIP-4844 blob transaction with versioned hashes but no blob fee
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            sidecar: Some(BlobTransactionSidecarVariant::from(zero_blob_sidecar())),
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        // Blob transaction should have max_fee_per_blob_gas filled
        assert!(
            filled.tx.max_fee_per_blob_gas().is_some(),
            "max_fee_per_blob_gas should be filled for blob tx"
        );
        assert!(
            filled.tx.blob_versioned_hashes().is_some(),
            "blob_versioned_hashes should be preserved"
        );
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_eip4844_preserves_blob_fee() {
        let address = Address::random();
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);

        let eth_api = mock_eth_api(accounts);

        let provided_blob_fee = 5000000u128;

        // EIP-4844 blob transaction with blob fee already set
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            transaction_type: Some(3), // EIP-4844
            sidecar: Some(BlobTransactionSidecarVariant::from(zero_blob_sidecar())),
            max_fee_per_blob_gas: Some(provided_blob_fee), // Already set
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        // Should preserve the provided blob fee
        assert_eq!(
            filled.tx.max_fee_per_blob_gas(),
            Some(provided_blob_fee),
            "should preserve provided max_fee_per_blob_gas"
        );
    }

    #[reth_concurrency::test]
    async fn test_fill_transaction_non_blob_tx_no_blob_fee() {
        let address = Address::random();
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);

        let eth_api = mock_eth_api(accounts);

        // EIP-1559 transaction without blob fields
        let tx_req = TransactionRequest {
            from: Some(address),
            to: Some(Address::random().into()),
            transaction_type: Some(2), // EIP-1559
            ..Default::default()
        };

        let filled =
            eth_api.fill_transaction(tx_req).await.expect("fill_transaction should succeed");

        // Non-blob transaction should NOT have blob fee filled
        assert!(
            filled.tx.max_fee_per_blob_gas().is_none(),
            "max_fee_per_blob_gas should not be set for non-blob tx"
        );
    }

    #[reth_concurrency::test]
    async fn sign_transaction_binds_to_node_chain_id() {
        // Signing must remain available to callers bounded only by EthTransactions.
        async fn sign<T: EthTransactions>(
            api: &T,
            request: RpcTxReq<T::NetworkTypes>,
        ) -> Result<Bytes, T::Error> {
            api.sign_transaction(request).await
        }

        let chain_id = DEV.chain().id();
        let eth_api = EthApi::builder(
            MockEthProvider::default().with_chain_spec(DEV.as_ref().clone()),
            testing_pool(),
            NoopNetwork::default().with_chain_id(chain_id),
            EthEvmConfig::new(DEV.clone()),
        )
        .build();
        let signers = DevSigner::random_signers(1);
        let address = signers[0].accounts()[0];
        eth_api.signers().write().extend(signers);

        let request =
            TransactionRequest::default().from(address).to(address).nonce(0).gas_limit(21_000);
        for mut request in
            [request.clone().gas_price(1), request.max_fee_per_gas(2).max_priority_fee_per_gas(1)]
        {
            for requested in [None, Some(chain_id)] {
                request.chain_id = requested;
                let raw = sign(&eth_api, request.clone()).await.unwrap();
                let tx = TransactionSigned::decode_2718_exact(&raw).unwrap();
                assert_eq!(tx.chain_id(), Some(chain_id));
            }
            request.chain_id = Some(1);
            let err = sign(&eth_api, request).await.unwrap_err();
            assert!(matches!(err, EthApiError::InvalidParams(message)
                if message == format!("chainId does not match node's (have=1, want={chain_id})")));
        }
    }
}
