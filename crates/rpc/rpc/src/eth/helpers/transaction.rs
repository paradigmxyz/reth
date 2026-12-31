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
    error::Eip4844PoolTransactionError, EthBlobTransactionSidecar, EthPoolTransaction,
    PoolTransaction, PoolTx,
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

        let rpc_hash = *pool_transaction.rpc_hash();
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

            // A forwarder may still return the witness-inclusive network hash.
            let hash = if hash == *pool_transaction.hash() { rpc_hash } else { hash };
            // Retain tx in local tx pool after forwarding, for local RPC usage.
            let _ = self.inner.add_pool_transaction(origin, pool_transaction).await;

            return Ok(hash);
        }

        // broadcast raw transaction to subscribers if there is any.
        self.broadcast_raw_transaction(tx);

        self.inner.add_pool_transaction(origin, pool_transaction).await?;

        Ok(rpc_hash)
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
        eip2935::{HISTORY_STORAGE_ADDRESS, HISTORY_STORAGE_CODE},
        eip4844::{Blob, Bytes48},
        eip8141::{Frame, FrameAddress, FrameLimits, FrameMode, MAX_FRAME_FEE},
    };
    use alloy_primitives::{bytes, map::AddressMap, Address, Bytes, Signature, U256};
    use alloy_rpc_types_eth::{
        request::TransactionRequest,
        state::{AccountOverride, EvmOverrides, StateOverride},
        BlockOverrides, FrameRequest,
    };
    use evm2::{
        interpreter::{opcode::op, GasTracker},
        precompiles::frame_verifiers,
    };
    use reth_chainspec::{ChainSpec, ChainSpecBuilder, DEV};
    use reth_concurrency::sync::atomic::{AtomicBool, Ordering};
    use reth_ethereum_primitives::TransactionSigned;
    use reth_evm::{NextBlockEnvAttributes, SenderRecoveryCache};
    use reth_evm_ethereum::EthEvmConfig;
    use reth_network_api::noop::NoopNetwork;
    use reth_primitives_traits::{SealedHeader, SignedTransaction};
    use reth_provider::{
        test_utils::{ExtendedAccount, MockEthProvider},
        ChainSpecProvider,
    };
    use reth_rpc_eth_api::{
        helpers::{
            config::{EthConfigApiServer, EthConfigHandler},
            pending_block::{BuildPendingEnv, PendingEnvBuilder},
            EthCall, SpawnBlocking,
        },
        node::RpcNodeCoreAdapter,
        RpcTxReq,
    };
    use reth_rpc_eth_types::GasCap;
    use reth_transaction_pool::{
        blobstore::InMemoryBlobStore,
        test_utils::{testing_pool, OkValidator, TestPool, TransactionGenerator},
        CoinbaseTipOrdering, EthPooledTransaction, Pool, PoolPooledTx, TransactionOrigin,
        TransactionPool,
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
        mock_eth_api_builder(accounts, ChainSpecBuilder::mainnet().cancun_activated().build())
            .send_raw_transaction_sync_timeout(send_raw_transaction_sync_timeout)
            .build()
    }

    fn mock_eth_api_builder(
        accounts: AddressMap<ExtendedAccount>,
        chain_spec: ChainSpec,
    ) -> crate::EthApiBuilder<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        let mock_provider = MockEthProvider::default().with_chain_spec(chain_spec);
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
            parent_beacon_block_root: Some(B256::ZERO),
            slot_number: mock_provider.chain_spec().is_bogota_active_at_timestamp(1).then_some(1),
            ..Default::default()
        };

        let genesis_hash = genesis_header.hash_slow();
        mock_provider.add_block(genesis_hash, Block::new(genesis_header, Default::default()));

        EthApi::builder(mock_provider, pool, NoopNetwork::default(), evm_config)
    }

    fn mock_frame_eth_api(
        accounts: AddressMap<ExtendedAccount>,
    ) -> EthApi<
        RpcNodeCoreAdapter<MockEthProvider, TestPool, NoopNetwork, EthEvmConfig>,
        EthRpcConverter<ChainSpec>,
    > {
        mock_eth_api_builder(accounts, ChainSpecBuilder::mainnet().bogota_activated().build())
            .send_raw_transaction_sync_timeout(Duration::from_secs(30))
            .build()
    }

    fn proof_frame(sender: Address, witness: &[u8]) -> Frame {
        let mut data = vec![0; 14];
        data[..2].fill(32);
        data.extend_from_slice(sender.as_slice());
        data.extend_from_slice(&[0; 32]);
        data.extend_from_slice(witness);
        Frame {
            mode: FrameMode::Proof,
            target: alloy_eips::eip8141::SECP256K1_VERIFIER.into(),
            data: data.into(),
            limits: FrameLimits { execution: 3100, state: 0 },
            ..Default::default()
        }
    }

    fn proof_request(sender: Address, witness: &[u8]) -> serde_json::Value {
        serde_json::to_value(FrameRequest::from(proof_frame(sender, witness))).unwrap()
    }

    fn raw_transfer_tx() -> Bytes {
        // https://etherscan.io/tx/0xa694b71e6c128a2ed8e2e0f6770bddbe52e3bb8f10e8472f9a79ab81497a8b5d
        bytes!("02f871018303579880850555633d1b82520894eee27662c2b8eba3cd936a23f039f3189633e4c887ad591c62bdaeb180c080a07ea72c68abfb8fca1bd964f0f99132ed9280261bdca3e549546c0205e800f7d0a05b4ef3039e9c9b9babc179a1878fb825b5aaf5aed2fa8744854150157b08d6f3")
    }

    #[reth_concurrency::test]
    async fn raw_transaction_recovery_shares_sender_cache() {
        let cache = SenderRecoveryCache::new(16);
        let eth_api = mock_eth_api_builder(
            Default::default(),
            ChainSpecBuilder::mainnet().cancun_activated().build(),
        )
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
            let eth_api = mock_eth_api_builder(
                Default::default(),
                ChainSpecBuilder::mainnet().cancun_activated().build(),
            )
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
            let eth_api = mock_eth_api_builder(
                Default::default(),
                ChainSpecBuilder::mainnet().cancun_activated().build(),
            )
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
        let eth_api =
            mock_eth_api_builder(accounts, ChainSpecBuilder::mainnet().cancun_activated().build())
                .max_blocking_io_requests(1)
                .build();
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
    async fn fill_frame_transaction_preserves_frame_limits() {
        let address = Address::random();
        let nonce = 42u64;
        let limits = FrameLimits { execution: 45_000, state: 7_000 };
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(nonce, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_frame_eth_api(accounts);

        let tx_req = TransactionRequest {
            from: Some(address),
            transaction_type: Some(0x06),
            frames: Some(vec![Frame { limits, ..Default::default() }.into()]),
            ..Default::default()
        };

        let filled = eth_api.fill_transaction(tx_req).await.expect("frame fill should succeed");
        let frame_tx = filled.tx.frame_transaction().expect("filled transaction should be a frame");

        assert_eq!(frame_tx.sender, address);
        assert_eq!(frame_tx.nonce, nonce);
        assert_eq!(frame_tx.nonce_keys, Some(vec![]));
        assert_eq!(frame_tx.chain_id, 1);
        assert_eq!(frame_tx.frames[0].limits, limits);
        assert_eq!(frame_tx.frames.len(), 1);
        assert_eq!(filled.tx.gas_limit(), frame_tx.calculate_gas_limit());

        let mut partial: TransactionRequest = frame_tx.clone().into();
        partial.max_fee = None;
        partial.set_frame_priority_fee(MAX_FRAME_FEE + U256::ONE);
        assert!(matches!(
            eth_api.fill_transaction(partial.clone()).await.unwrap_err(),
            EthApiError::TransactionConversionError(
                reth_rpc_convert::TransactionConversionError::FromTxReq(err)
            ) if err == "EIP-8141 fee fields must fit in 128 bits"
        ));

        let priority = U256::ONE << 96;
        partial.set_frame_priority_fee(priority);
        let filled = eth_api.fill_transaction(partial).await.unwrap();
        let tx = filled.tx.frame_transaction().unwrap();
        assert_eq!(tx.fees.max_priority_fee_per_gas, priority);
        assert_eq!(
            tx.fees.max_fee,
            U256::from(tx.calculate_gas_limit()) * (U256::from(2_000_000_000u64) + priority)
        );
    }

    #[reth_concurrency::test]
    async fn send_frame_transaction_fills_and_signs_inline_proofs() {
        let signers = DevSigner::random_signers(1);
        let sender = signers[0].accounts()[0];
        let base = mock_frame_eth_api(AddressMap::from_iter([(
            sender,
            ExtendedAccount::new(0, U256::MAX),
        )]));
        let pool = Pool::new(
            OkValidator::<EthPooledTransaction>::default(),
            CoinbaseTipOrdering::default(),
            InMemoryBlobStore::default(),
            Default::default(),
        );
        let api = EthApi::builder(
            base.provider().clone(),
            pool,
            NoopNetwork::default(),
            base.evm_config().clone(),
        )
        .build();
        api.signers().write().extend(signers);
        let request = TransactionRequest {
            from: Some(sender),
            frames: Some(vec![
                proof_frame(sender, &[]).into(),
                FrameRequest { mode: FrameMode::Verify, flags: 3, ..Default::default() },
            ]),
            ..Default::default()
        };
        let filled = api.fill_transaction(request.clone()).await.unwrap();
        let unsigned = filled.tx.frame_transaction().unwrap();
        let estimate = EthCall::estimate_gas_at(
            &api,
            unsigned.clone().into(),
            BlockId::latest(),
            EvmOverrides::default(),
        )
        .await
        .unwrap();
        let signed = api.sign_transaction(unsigned.clone().into()).await.unwrap();
        let hash = api.send_transaction_request(request.clone()).await.unwrap();
        let err = api.send_transaction_request(request).await.unwrap_err();
        assert!(matches!(
            err,
            EthApiError::InvalidParams(message)
                if message == "specify the nonce to replace the sender's pending transaction"
        ));
        let pooled =
            api.pool().get(&hash).unwrap().transaction.clone().into_consensus().into_inner();
        assert_eq!(pooled.encoded_2718().as_slice(), signed.as_ref());
        let tx = pooled.frame_transaction().unwrap();
        assert_eq!(hash, tx.signature_hash());
        assert_eq!(estimate, U256::from(tx.gas_limit()));
        let mut input = tx.frames[0].data.to_vec();
        input[34..66].copy_from_slice(tx.signature_hash().as_slice());
        let mut gas = GasTracker::new_isolated(frame_verifiers::SECP256K1_GAS, 0);
        frame_verifiers::secp256k1(&input, &mut gas).unwrap();
        assert!(tx.frames[1].limits.execution > 0);
        assert_eq!(tx.nonce, 0);
        assert_eq!(tx.chain_id, 1);

        // With gas limits supplied, offline filling can prepare the next nonce.
        let mut offline: TransactionRequest = unsigned.clone().into();
        offline.nonce = None;
        assert_eq!(api.fill_transaction(offline).await.unwrap().tx.nonce(), 1);

        let mut replacement = unsigned.clone();
        replacement.fees.max_fee *= U256::from(2);
        replacement.fees.max_priority_fee_per_gas *= U256::from(2);
        let replacement_hash = api.send_transaction_request(replacement.into()).await.unwrap();
        assert!(api.pool().get(&hash).is_none());
        assert!(api.pool().get(&replacement_hash).is_some());

        // The selected block escrows less than the signed budget. Both simulation and the
        // public pool require the sender to cover the entire budget.
        let budget = tx.fees.max_fee;
        for balance in [budget, budget - U256::ONE] {
            api.provider().add_account(sender, ExtendedAccount::new(0, balance));
            let result =
                EthCall::simulate_frame_transaction(&api, signed.clone(), Some(BlockId::latest()))
                    .await
                    .unwrap();
            if balance == budget {
                assert!(result.valid, "{result:?}");
                assert!(result.max_cost < balance);
            } else {
                assert!(!result.valid);
                assert_eq!(result.max_cost, budget);
                assert_eq!(
                    result.violation.as_deref(),
                    Some("payer cannot cover maximum transaction cost")
                );
            }
        }
    }

    #[reth_concurrency::test]
    async fn fill_frame_transaction_preserves_proof_placeholders() {
        let address = Address::random();
        let nonce = 42u64;
        let limits = FrameLimits { execution: 45_000, state: 7_000 };
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(nonce, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let eth_api = mock_frame_eth_api(accounts);

        let tx_req = TransactionRequest {
            from: Some(address),
            transaction_type: Some(0x06),
            frames: Some(vec![
                proof_frame(address, &[]).into(),
                Frame { limits, ..Default::default() }.into(),
            ]),
            ..Default::default()
        };

        let filled = eth_api.fill_transaction(tx_req).await.expect("frame fill should succeed");
        let frame_tx = filled.tx.frame_transaction().expect("filled transaction should be a frame");

        assert_eq!(frame_tx.sender, address);
        assert_eq!(frame_tx.nonce, nonce);
        assert_eq!(frame_tx.nonce_keys, Some(vec![]));
        assert_eq!(frame_tx.chain_id, 1);
        assert_eq!(frame_tx.frames[1].limits, limits);
        assert_eq!(frame_tx.frames.len(), 2);
        assert_eq!(frame_tx.frames[0].data, proof_frame(address, &[]).data);
        let mut completed = frame_tx.clone();
        completed.frames[0] = proof_frame(address, &[0; 65]);
        let fee_rate = U256::from(2_000_000_000u64) + frame_tx.fees.max_priority_fee_per_gas;
        assert!(frame_tx.fees.max_fee >= U256::from(completed.gas_limit()) * fee_rate);
        let json = serde_json::to_value(&filled).unwrap();
        assert!(json["tx"].get("signatures").is_none());
        assert_eq!(filled.tx.gas_limit(), frame_tx.calculate_gas_limit());
    }

    #[reth_concurrency::test]
    async fn fill_frame_transaction_estimates_missing_limits_and_preserves_zero() {
        let address = Address::random();
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64)),
        )]);
        let api = mock_frame_eth_api(accounts);
        for state in [None, Some("0x0")] {
            let mut frame = serde_json::json!({"mode":"0x1", "flags":"0x3", "data":"0x"});
            if let Some(state) = state {
                frame["stateGas"] = state.into();
            }
            let request: TransactionRequest = serde_json::from_value(serde_json::json!({
                "type":"0x6", "from": address, "frames":[proof_request(address, &[]), frame]
            }))
            .unwrap();
            let estimated = EthCall::estimate_gas_at(
                &api,
                request.clone(),
                BlockId::latest(),
                EvmOverrides::default(),
            )
            .await
            .unwrap();
            EthCall::call(&api, request.clone(), Some(BlockId::latest()), EvmOverrides::default())
                .await
                .unwrap();
            let filled = api.fill_transaction(request).await.unwrap();
            let transaction = filled.tx.frame_transaction().unwrap();
            assert!(transaction.frames[1].limits.execution > 0);
            assert_eq!(transaction.frames[1].limits.state, 0);
            assert!(transaction.frames[1].limits.execution < 100_000);
            let mut completed = transaction.clone();
            completed.frames[0] = proof_frame(address, &[0; 65]);
            assert!(estimated >= U256::from(completed.gas_limit()));

            let capped_api = mock_eth_api_builder(
                AddressMap::from_iter([(address, ExtendedAccount::new(0, U256::MAX))]),
                ChainSpecBuilder::mainnet().bogota_activated().build(),
            )
            .gas_cap(GasCap(transaction.gas_limit()))
            .build();
            let error = EthCall::estimate_gas_at(
                &capped_api,
                transaction.clone().into(),
                BlockId::latest(),
                EvmOverrides::default(),
            )
            .await
            .unwrap_err();
            assert_eq!(error.to_string(), "frame transaction exceeds the RPC gas cap");
        }
    }

    #[reth_concurrency::test]
    async fn fill_frame_transaction_estimates_omitted_native_proof_gas() {
        let sender = Address::repeat_byte(0x11);
        let api = mock_frame_eth_api(AddressMap::from_iter([(
            sender,
            ExtendedAccount::new(0, U256::MAX),
        )]));
        let mut proof = proof_request(sender, &[]);
        proof.as_object_mut().unwrap().remove("executionGas");
        proof.as_object_mut().unwrap().remove("stateGas");
        let request = serde_json::from_value(serde_json::json!({
            "type":"0x6", "from":sender,
            "frames":[proof, {"mode":"0x1", "flags":"0x3", "data":"0x"}]
        }))
        .unwrap();
        let filled = api.fill_transaction(request).await.unwrap();
        let frames = &filled.tx.frame_transaction().unwrap().frames;
        assert!((3100..4000).contains(&frames[0].limits.execution));
        assert_eq!(frames[0].limits.state, 0);
        assert!(frames[1].limits.execution > 0);
    }

    #[reth_concurrency::test]
    async fn fill_frame_transaction_uses_execution_budget_without_reserving_unused_state() {
        let sender = Address::random();
        let target = Address::random();
        let cap = 120_000;
        let accounts = AddressMap::from_iter([
            (
                sender,
                ExtendedAccount::new(0, U256::MAX)
                    .with_bytecode(bytes!("610bb85b60019003806003575060035f5faa00")),
            ),
            (target, ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("00"))),
        ]);
        let api =
            mock_eth_api_builder(accounts, ChainSpecBuilder::mainnet().bogota_activated().build())
                .gas_cap(GasCap(cap))
                .build();
        let request = TransactionRequest {
            from: Some(sender),
            frames: Some(vec![
                FrameRequest { mode: FrameMode::Verify, flags: 3, ..Default::default() },
                FrameRequest {
                    mode: FrameMode::Default,
                    target: target.into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let filled = api.fill_transaction(request).await.unwrap();
        let tx = filled.tx.frame_transaction().unwrap();
        assert!(tx.frames[0].limits.execution > cap / 2);
        assert!(tx.frames.iter().all(|frame| frame.limits.state == 0));
        assert!(tx.calculate_gas_limit() <= cap);
    }

    #[reth_concurrency::test]
    async fn fill_frame_transaction_preserves_state_between_frames() {
        let sender = Address::random();
        let target = Address::random();
        let code = alloy_primitives::hex!("5f35156011575f546001146016575f5ffd5b60015f555b00");
        let api = mock_frame_eth_api(AddressMap::from_iter([
            (sender, ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64))),
            (
                target,
                ExtendedAccount::new(0, U256::ZERO).with_bytecode(Bytes::copy_from_slice(&code)),
            ),
        ]));
        let request = serde_json::from_value(serde_json::json!({
            "type":"0x6", "from":sender,
            "frames":[
                proof_request(sender, &[]),
                {"mode":"0x1", "flags":"0x3", "data":"0x"},
                {"mode":"0x2", "target":target},
                {"mode":"0x2", "target":target, "data":"0x0000000000000000000000000000000000000000000000000000000000000001"}
            ]
        })).unwrap();
        let filled = api.fill_transaction(request).await.unwrap();
        let frames = &filled.tx.frame_transaction().unwrap().frames;
        assert!(frames[2].limits.state > 0);
        assert_eq!(frames[3].limits.state, 0);
        assert!(frames[2].limits.execution > 0);
    }

    #[reth_concurrency::test]
    async fn fill_frame_limits_preserves_independent_block_budgets() {
        let sender = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0xbb);
        let block_limit = 1_000_000;
        let accounts = AddressMap::from_iter([(
            sender,
            ExtendedAccount::new(0, U256::MAX).with_bytecode(bytes!("60035f5faa00")),
        )]);
        let api = mock_frame_eth_api(accounts.clone());
        let request = TransactionRequest {
            from: Some(sender),
            frames: Some(vec![
                Frame {
                    mode: FrameMode::Verify,
                    flags: 3,
                    limits: FrameLimits { execution: 20_000, state: 0 },
                    ..Default::default()
                }
                .into(),
                Frame {
                    mode: FrameMode::Default,
                    target: target.into(),
                    limits: FrameLimits { execution: 500_000, state: 600_000 },
                    ..Default::default()
                }
                .into(),
                FrameRequest {
                    mode: FrameMode::Default,
                    target: target.into(),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };
        let overrides = EvmOverrides {
            block: Some(Box::new(BlockOverrides {
                gas_limit: Some(block_limit),
                base_fee: Some(U256::ONE),
                ..Default::default()
            })),
            ..Default::default()
        };
        let available_permits = api.blocking_io_task_guard().available_permits();
        let estimated =
            EthCall::estimate_gas_at(&api, request.clone(), BlockId::latest(), overrides.clone())
                .await
                .unwrap();
        assert!(estimated > U256::from(block_limit));
        assert_eq!(api.blocking_io_task_guard().available_permits(), available_permits);
        for (execution, state, expected) in [
            (block_limit, 600_000, "frame transaction exceeds the execution gas cap"),
            (500_000, block_limit + 1, "frame transaction exceeds the state gas cap"),
        ] {
            let mut request = request.clone();
            let frame = &mut request.frames.as_mut().unwrap()[1];
            frame.execution_gas = Some(execution);
            frame.state_gas = Some(state);
            assert_eq!(
                EthCall::estimate_gas_at(&api, request, BlockId::latest(), overrides.clone())
                    .await
                    .unwrap_err()
                    .to_string(),
                expected
            );
        }
        let mut fee_capped = request.clone();
        fee_capped.max_fee = Some(U256::from(block_limit));
        assert_eq!(
            EthCall::estimate_gas_at(&api, fee_capped, BlockId::latest(), overrides.clone())
                .await
                .unwrap_err()
                .to_string(),
            "frame transaction exceeds the gas cap"
        );
        let rpc_capped =
            mock_eth_api_builder(accounts, ChainSpecBuilder::mainnet().bogota_activated().build())
                .gas_cap(GasCap(block_limit))
                .build();
        assert_eq!(
            EthCall::estimate_gas_at(
                &rpc_capped,
                request.clone(),
                BlockId::latest(),
                overrides.clone()
            )
            .await
            .unwrap_err()
            .to_string(),
            "frame transaction exceeds the gas cap"
        );
        api.blocking_io_task_guard().close();
        assert!(matches!(
            EthCall::estimate_gas_at(&api, request, BlockId::latest(), overrides).await,
            Err(EthApiError::InternalEthError)
        ));
    }

    #[reth_concurrency::test]
    async fn frame_estimation_rejects_missing_limits_with_supplied_proof() {
        let address = Address::random();
        let api = mock_frame_eth_api(AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::MAX),
        )]));
        let request: TransactionRequest = serde_json::from_value(serde_json::json!({
            "type":"0x6", "from":address, "frames":[proof_request(address, &[1]), {"mode":"0x1", "flags":"0x3", "data":"0x"}]
        }))
        .unwrap();
        assert_eq!(
            EthCall::create_access_list_at(&api, request.clone(), None, None)
                .await
                .unwrap_err()
                .to_string(),
            "signed frame transactions must include both frame gas limits"
        );
        assert_eq!(
            api.fill_transaction(request).await.unwrap_err().to_string(),
            "signed frame transactions must include their sender, nonce, chainId, frames, and fees before filling"
        );
    }

    #[reth_concurrency::test]
    async fn fill_frame_transaction_fills_limits_with_zero_contract_proof() {
        let sender = Address::repeat_byte(0x11);
        let verifier = Address::repeat_byte(0x22);
        let api = mock_frame_eth_api(AddressMap::from_iter([
            (sender, ExtendedAccount::new(0, U256::MAX).with_bytecode(bytes!("60035f5faa00"))),
            (verifier, ExtendedAccount::new(0, U256::ZERO).with_bytecode(bytes!("00"))),
        ]));
        let request = |proof: u8| {
            // The claim layout is shared with the protocol verifier fixture.
            let data = proof_frame(sender, &[proof; 65]).data;
            serde_json::from_value::<TransactionRequest>(serde_json::json!({
                "type":"0x6", "from":sender,
                "frames":[
                    {"mode":"0x3", "target":verifier, "data":data},
                    {"mode":"0x1", "flags":"0x3", "data":"0x"}
                ]
            }))
            .unwrap()
        };
        let filled = api.fill_transaction(request(0)).await.unwrap();
        let frames = &filled.tx.frame_transaction().unwrap().frames;
        assert_eq!(frames[0].data, proof_frame(sender, &[0; 65]).data);
        assert!(frames[0].limits.execution > 0);
        assert!(frames[1].limits.execution > 0);
        // A non-zero contract proof is treated as signed, so its limits must be supplied.
        assert_eq!(
            api.fill_transaction(request(1)).await.unwrap_err().to_string(),
            "signed frame transactions must include their sender, nonce, chainId, frames, and fees before filling"
        );
    }

    #[reth_concurrency::test]
    async fn frame_estimation_does_not_replace_explicit_zero_execution() {
        let address = Address::random();
        let api = mock_frame_eth_api(AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::MAX),
        )]));
        let request: TransactionRequest = serde_json::from_value(serde_json::json!({
            "type":"0x6", "from":address, "frames":[proof_request(address, &[]), {"mode":"0x1", "flags":"0x3", "data":"0x", "executionGas":"0x0"}]
        })).unwrap();
        let access_list_error =
            EthCall::create_access_list_at(&api, request.clone(), None, None).await.unwrap_err();
        let fill_error = api.fill_transaction(request).await.unwrap_err();
        assert_eq!(access_list_error.to_string(), fill_error.to_string());
        assert!(matches!(
            fill_error,
            EthApiError::InvalidTransaction(
                reth_rpc_eth_types::RpcInvalidTransactionError::FrameTransaction(
                    evm2::registry::HandlerError::InvalidFrameTransaction(
                        evm2::registry::FrameTransactionError::VerifyFrameFailed
                    )
                )
            )
        ));
    }

    #[reth_concurrency::test]
    async fn estimate_frame_transaction_returns_derived_outer_limit() {
        let address = Address::random();
        let limits = FrameLimits { execution: 45_000, state: 7_000 };
        let accounts = AddressMap::from_iter([(
            address,
            ExtendedAccount::new(0, U256::from(10_000_000_000_000_000_000u64))
                .with_bytecode(Bytes::from_static(&[0x60, 0x03, 0x5f, 0x5f, 0xaa, 0x00])),
        )]);
        let eth_api = mock_frame_eth_api(accounts);
        let tx_req = TransactionRequest {
            from: Some(address),
            transaction_type: Some(0x06),
            // The outer RPC field must not override the canonical reservation derived from the
            // frame execution and state limits.
            gas: Some(1),
            frames: Some(vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                target: FrameAddress::from(address),
                limits,
                ..Default::default()
            }
            .into()]),
            ..Default::default()
        };
        let expected = eth_api
            .converter()
            .build_simulate_v1_transaction(TransactionRequest {
                nonce: Some(0),
                nonce_keys: Some(vec![]),
                gas: None,
                max_fee: Some(MAX_FRAME_FEE),
                max_priority_fee_per_gas: Some(0),
                ..tx_req.clone()
            })
            .expect("frame request should convert")
            .gas_limit();

        let estimate = |request| {
            EthCall::estimate_gas_at(&eth_api, request, BlockId::latest(), EvmOverrides::default())
        };
        assert_eq!(estimate(tx_req.clone()).await.unwrap(), U256::from(expected));

        // The completed frames have 128 ordinary RLP bytes and 6,772 signature bytes.
        let proof = Frame {
            mode: FrameMode::Proof,
            target: alloy_eips::eip8141::LEANSPHINCS_VERIFIER.into(),
            limits: FrameLimits { execution: 23_600, state: 0 },
            data: [&[40, 40][..], &[1; 40], &[0; 40]].concat().into(),
            ..Default::default()
        };
        let verify = Frame {
            mode: FrameMode::Verify,
            flags: 3,
            limits: FrameLimits { execution: 10_000, state: 0 },
            ..Default::default()
        };
        let request =
            TransactionRequest { frames: Some(vec![proof.into(), verify.into()]), ..tx_req };
        let floor = 12_000 + 128 * 64 + 6_772 * 48;
        assert_eq!(estimate(request).await.unwrap(), U256::from(floor));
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

    #[reth_concurrency::test]
    async fn sign_frame_transaction_rejects_noncanonical_outer_fields() {
        let api = mock_frame_eth_api(AddressMap::default());
        let signers = DevSigner::random_signers(1);
        let sender = signers[0].accounts()[0];
        api.signers().write().extend(signers);
        let request = TransactionRequest {
            from: Some(sender),
            nonce: Some(0),
            max_fee: Some(U256::from(100_000)),
            max_priority_fee_per_gas: Some(0),
            frames: Some(vec![Frame {
                mode: FrameMode::Verify,
                flags: 3,
                limits: FrameLimits { execution: 1000, state: 0 },
                ..Default::default()
            }
            .into()]),
            ..Default::default()
        };
        api.sign_transaction(request.clone()).await.unwrap();
        let mut with_input = request.clone();
        with_input.input = Bytes::from_static(&[1]).into();
        for request in [request.clone().to(sender), request.value(U256::ONE), with_input] {
            let error = api.sign_transaction(request).await.unwrap_err();
            assert!(matches!(error, EthApiError::InvalidParams(message)
                if message == "EIP-8141 transaction request contains non-canonical outer fields"));
        }
    }

    #[derive(Default)]
    struct ChangingRandao(AtomicBool);

    impl PendingEnvBuilder<EthEvmConfig> for ChangingRandao {
        fn pending_env_attributes(
            &self,
            parent: &SealedHeader<Header>,
            overrides: Option<&BlockOverrides>,
        ) -> Result<NextBlockEnvAttributes, EthApiError> {
            let mut attrs = NextBlockEnvAttributes::build_pending_env(parent, overrides);
            attrs.prev_randao = if self.0.swap(true, Ordering::Relaxed) {
                B256::ZERO
            } else {
                B256::with_last_byte(0x80)
            };
            Ok(attrs)
        }
    }

    #[reth_concurrency::test]
    async fn create_access_list_estimates_frame_limits_with_state_overrides() {
        let sender = Address::repeat_byte(0x11);
        let target = Address::repeat_byte(0x22);
        // Use the history contract's parent hash as a storage key in the target.
        let mut code = vec![op::PUSH1, 32, op::PUSH0, op::PUSH1, 32, op::PUSH0, op::PUSH20];
        code.extend_from_slice(HISTORY_STORAGE_ADDRESS.as_slice());
        code.extend_from_slice(&[
            op::GAS,
            op::STATICCALL,
            op::POP,
            op::PUSH0,
            op::MLOAD,
            op::SLOAD,
            op::STOP,
        ]);
        let accounts = AddressMap::from_iter([
            (sender, ExtendedAccount::new(0, U256::MAX)),
            (target, ExtendedAccount::new(0, U256::ZERO).with_bytecode(code.into())),
            (
                HISTORY_STORAGE_ADDRESS,
                ExtendedAccount::new(1, U256::ZERO).with_bytecode(HISTORY_STORAGE_CODE.clone()),
            ),
        ]);
        let api =
            mock_eth_api_builder(accounts, ChainSpecBuilder::mainnet().bogota_activated().build())
                .with_pending_env_builder(ChangingRandao::default())
                .build();
        // MLOAD(PREVRANDAO) before approval costs more in the first pending environment.
        // Looking up pending again for estimation would give VERIFY too little gas.
        let overrides = StateOverride::from_iter([(
            sender,
            AccountOverride { code: Some(bytes!("44515060035f5faa00")), ..Default::default() },
        )]);
        let parent_hash =
            api.provider().sealed_header_by_id(BlockId::latest()).unwrap().unwrap().hash();
        assert_ne!(parent_hash, B256::ZERO);
        for (at, execution_gas, state_gas, expected_key) in [
            (None, None, None, B256::ZERO),
            (Some(BlockId::pending()), None, None, parent_hash),
            (Some(BlockId::pending()), Some(100_000), Some(0), parent_hash),
        ] {
            let request = TransactionRequest {
                from: Some(sender),
                frames: Some(vec![
                    FrameRequest {
                        mode: FrameMode::Verify,
                        flags: 3,
                        execution_gas,
                        state_gas: Some(0),
                        ..Default::default()
                    },
                    FrameRequest {
                        mode: FrameMode::Default,
                        target: target.into(),
                        // Keep inner-call gas fixed while estimating the VERIFY limit.
                        execution_gas: Some(100_000),
                        state_gas,
                        ..Default::default()
                    },
                ]),
                ..Default::default()
            };
            let result = EthCall::create_access_list_at(&api, request, at, Some(overrides.clone()))
                .await
                .unwrap();
            assert_eq!(result.error, None);
            assert!(result.gas_used > U256::ZERO);
            let entry = result.access_list.0.iter().find(|item| item.address == target).unwrap();
            assert_eq!(entry.storage_keys, vec![expected_key]);
        }
    }

    #[reth_concurrency::test]
    async fn create_access_list_reports_hasclaim_outside_frame_transaction() {
        let api = mock_frame_eth_api(AddressMap::default());
        let module = reth_rpc_eth_api::EthApiServer::into_rpc(api);
        let to = Address::repeat_byte(0x77);
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "eth_createAccessList",
            "params": [
                {"from": Address::repeat_byte(0x11), "to": to},
                "latest",
                // PUSH0 PUSH0 PUSH0 HASCLAIM. The access list inspector skips these opcodes.
                {(to.to_string()): {"code": "0x5f5f5fb4"}},
            ],
        });
        let (response, _) = module.raw_json_request(&request.to_string(), 1).await.unwrap();
        let response = serde_json::from_str::<serde_json::Value>(&response).unwrap();
        assert_eq!(response["result"]["error"], "EVM error: OpcodeNotFound");
        assert_eq!(response["result"]["accessList"], serde_json::json!([]));
    }

    #[reth_concurrency::test]
    async fn eth_config_reports_pq_registration_predeploys_from_bogota() {
        let api = mock_eth_api_builder(
            AddressMap::default(),
            ChainSpecBuilder::mainnet().amsterdam_activated().with_bogota_at(10).build(),
        )
        .build();
        let handler = EthConfigHandler::new(api.provider().clone(), api.evm_config().clone());
        let config = serde_json::to_value(EthConfigApiServer::config(&handler).unwrap()).unwrap();
        assert_eq!(config["next"]["activationTime"], 10);
        for (name, address) in [
            (
                "VALIDATOR_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS",
                "0x8874c93c00294137fc7f76089058d1cdf40a8483",
            ),
            (
                "BUILDER_PQ_REGISTRATION_REQUEST_PREDEPLOY_ADDRESS",
                "0xb02e5e352e1abbd14ebb6968110cac90270b8483",
            ),
        ] {
            assert!(config["current"]["systemContracts"].get(name).is_none());
            for fork in ["next", "last"] {
                assert_eq!(config[fork]["systemContracts"][name], address);
            }
        }
        for fork in ["next", "last"] {
            assert!(config[fork]["systemContracts"].get("LEANXMSS_VERIFIER_ADDRESS").is_none());
        }
    }
}
