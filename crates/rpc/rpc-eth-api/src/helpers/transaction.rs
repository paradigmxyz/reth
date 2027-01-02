//! Database access for `eth_` transaction RPC methods. Loads transaction and receipt data w.r.t.
//! network.

use super::{EthApiSpec, EthSigner, LoadBlock, LoadFee, LoadReceipt, LoadState, SpawnBlocking};
use crate::{
    helpers::{estimate::EstimateCall, spec::SignersForRpc},
    FromEthApiError, FullEthApiTypes, IntoEthApiError, RpcNodeCore, RpcNodeCoreExt, RpcReceipt,
    RpcTransaction,
};
use alloy_consensus::{
    transaction::{TransactionMeta, TxHashRef},
    BlockHeader, Transaction,
};
use alloy_dyn_abi::TypedData;
use alloy_eip7928::bal::DecodedBal;
use alloy_eips::{
    eip2718::Encodable2718, eip4844::DATA_GAS_PER_BLOB, eip8141::MAX_FRAME_FEE, BlockId,
};
use alloy_network::{TransactionBuilder, TransactionBuilder4844};
use alloy_primitives::{Address, Bytes, TxHash, B256, U256};
use alloy_rpc_types_eth::{state::EvmOverrides, TransactionInfo, TransactionRequest};
use evm2::evm::Bal as EvmBal;
use futures::{Future, StreamExt};
use reth_chain_state::CanonStateSubscriptions;
use reth_evm::EvmEnv;
use reth_network_api::NetworkInfo;
use reth_primitives_traits::{
    BlockBody, Recovered, RecoveredBlock, SignedTransaction, TxTy, WithEncoded,
};
use reth_rpc_convert::{transaction::RpcConvert, RpcTxReq, TransactionConversionError};
use reth_rpc_eth_types::{
    block::convert_transaction_receipt,
    transaction::{frame_gas_with_proofs, has_signed_frame_proofs},
    utils::{binary_search, decode_raw_transaction},
    EthApiError::{self, TransactionConfirmationTimeout},
    EthResult, FillTransaction, SignError, TransactionSource,
};
use reth_storage_api::{
    BlockNumReader, BlockReaderIdExt, ProviderBlock, ProviderReceipt, ProviderTx,
    TransactionsProvider,
};
use reth_transaction_pool::{
    PoolPooledTx, PoolTransaction, PoolTx, TransactionOrigin, TransactionPool,
};
use std::{sync::Arc, time::Duration};

/// Transaction related functions for the [`EthApiServer`](crate::EthApiServer) trait in
/// the `eth_` namespace.
///
/// This includes utilities for transaction tracing, transacting and inspection.
///
/// Async functions that are spawned onto the
/// [`BlockingTaskPool`](reth_tasks::pool::BlockingTaskPool) begin with `spawn_`
///
/// ## Calls
///
/// There are subtle differences between when transacting [`RpcTxReq`]:
///
/// The endpoints `eth_call` and `eth_estimateGas` and `eth_createAccessList` should always
/// __disable__ the base fee check in the EVM environment.
///
/// The behaviour for tracing endpoints is not consistent across clients.
/// Geth also disables the basefee check for tracing: <https://github.com/ethereum/go-ethereum/blob/bc0b87ca196f92e5af49bd33cc190ef0ec32b197/eth/tracers/api.go#L955-L955>
/// Erigon does not: <https://github.com/ledgerwatch/erigon/blob/aefb97b07d1c4fd32a66097a24eddd8f6ccacae0/turbo/transactions/tracing.go#L209-L209>
///
/// See also <https://github.com/paradigmxyz/reth/issues/6240>
///
/// This implementation follows the behaviour of Geth and disables the basefee check for tracing.
pub trait EthTransactions: LoadTransaction<Provider: BlockReaderIdExt> {
    /// Returns a handle for signing data.
    ///
    /// Signer access in default (L1) trait method implementations.
    fn signers(&self) -> &SignersForRpc<Self::Provider, Self::NetworkTypes>;

    /// Returns a list of addresses owned by provider.
    fn accounts(&self) -> Vec<Address> {
        self.signers().read().iter().flat_map(|s| s.accounts()).collect()
    }

    /// Returns the timeout duration for `send_raw_transaction_sync` RPC method.
    fn send_raw_transaction_sync_timeout(&self) -> Duration {
        self.eth_api_settings().send_raw_transaction_sync_timeout
    }

    /// Decodes and recovers the transaction and submits it to the pool.
    ///
    /// Returns the hash of the transaction.
    fn send_raw_transaction(
        &self,
        tx: Bytes,
    ) -> impl Future<Output = Result<B256, Self::Error>> + Send {
        async move {
            let pool_transaction = self.recover_raw_pool_transaction(&tx)?;
            self.send_pool_transaction(
                TransactionOrigin::Local,
                WithEncoded::new(tx, pool_transaction),
            )
            .await
        }
    }

    /// Decodes and recovers a raw pool transaction, sharing sender recovery when configured.
    fn recover_raw_pool_transaction(&self, tx: &[u8]) -> Result<PoolTx<Self::Pool>, Self::Error> {
        match self.eth_api_settings().sender_recovery_cache.as_ref() {
            Some(cache) => {
                <PoolTx<Self::Pool> as PoolTransaction>::recover_raw_transaction_with_cache(
                    tx, cache,
                )
            }
            None => <PoolTx<Self::Pool> as PoolTransaction>::recover_raw_transaction(tx),
        }
        .map_err(Self::Error::from_eth_err)
    }

    /// Submits the transaction to the pool with the given [`TransactionOrigin`].
    fn send_transaction(
        &self,
        origin: TransactionOrigin,
        tx: WithEncoded<Recovered<PoolPooledTx<Self::Pool>>>,
    ) -> impl Future<Output = Result<B256, Self::Error>> + Send {
        async move {
            let (encoded, recovered) = tx.split();
            let pool_transaction =
                <Self::Pool as TransactionPool>::Transaction::from_pooled(recovered);

            self.send_pool_transaction(origin, WithEncoded::new(encoded, pool_transaction)).await
        }
    }

    /// Submits the pool transaction to the pool with the given [`TransactionOrigin`].
    fn send_pool_transaction(
        &self,
        origin: TransactionOrigin,
        tx: WithEncoded<PoolTx<Self::Pool>>,
    ) -> impl Future<Output = Result<B256, Self::Error>> + Send;

    /// Decodes and recovers the transaction and submits it to the pool.
    ///
    /// And awaits the receipt.
    fn send_raw_transaction_sync(
        &self,
        tx: Bytes,
        timeout_ms: Option<u64>,
    ) -> impl Future<Output = Result<RpcReceipt<Self::NetworkTypes>, Self::Error>> + Send
    where
        Self: LoadReceipt,
    {
        let this = self.clone();
        let configured_timeout = self.send_raw_transaction_sync_timeout();
        let timeout_duration = timeout_ms
            .filter(|timeout_ms| *timeout_ms > 0)
            .map(Duration::from_millis)
            .map(|timeout| timeout.min(configured_timeout))
            .unwrap_or(configured_timeout);
        async move {
            let mut stream = this.provider().canonical_state_stream();
            let hash = EthTransactions::send_raw_transaction(&this, tx).await?;
            reth_concurrency::_async::time::timeout(timeout_duration, async {
                while let Some(notification) = stream.next().await {
                    let chain = notification.committed();
                    if let Some((block, tx, receipt, all_receipts)) =
                        chain.find_transaction_and_receipt_by_hash(hash) &&
                        let Some(receipt) = convert_transaction_receipt(
                            block,
                            all_receipts,
                            tx,
                            receipt,
                            this.converter(),
                        )
                        .transpose()?
                    {
                        return Ok(receipt);
                    }
                }
                Err(Self::Error::from_eth_err(TransactionConfirmationTimeout {
                    hash,
                    duration: timeout_duration,
                }))
            })
            .await
            .unwrap_or_else(|_elapsed| {
                Err(Self::Error::from_eth_err(TransactionConfirmationTimeout {
                    hash,
                    duration: timeout_duration,
                }))
            })
        }
    }

    /// Returns the transaction by hash.
    ///
    /// Checks the pool and state.
    ///
    /// Returns `Ok(None)` if no matching transaction was found.
    #[expect(clippy::complexity)]
    fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> impl Future<
        Output = Result<Option<TransactionSource<ProviderTx<Self::Provider>>>, Self::Error>,
    > + Send {
        LoadTransaction::transaction_by_hash(self, hash)
    }

    /// Returns all transactions from the local pending pool.
    fn pending_transactions(&self) -> Result<Vec<RpcTransaction<Self::NetworkTypes>>, Self::Error> {
        self.pool()
            .pending_transactions()
            .into_iter()
            .map(|tx| self.converter().fill_pending(tx.transaction.clone_into_consensus()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(Self::Error::from)
    }

    /// Get all transactions in the block with the given hash.
    ///
    /// Returns `None` if block does not exist.
    #[expect(clippy::type_complexity)]
    fn transactions_by_block(
        &self,
        block: B256,
    ) -> impl Future<Output = Result<Option<Vec<ProviderTx<Self::Provider>>>, Self::Error>> + Send
    {
        async move {
            self.cache()
                .get_recovered_block(block)
                .await
                .map(|b| b.map(|b| b.body().transactions().to_vec()))
                .map_err(Self::Error::from_eth_err)
        }
    }

    /// Returns the EIP-2718 encoded transaction by hash.
    ///
    /// If this is a pooled EIP-4844 transaction, the blob sidecar is included.
    ///
    /// Checks the pool and state.
    ///
    /// Returns `Ok(None)` if no matching transaction was found.
    fn raw_transaction_by_hash(
        &self,
        hash: B256,
    ) -> impl Future<Output = Result<Option<Bytes>, Self::Error>> + Send {
        async move {
            // Note: this is mostly used to fetch pooled transactions so we check the pool first
            if let Some(pooled) = self.pool().get(&hash) &&
                *pooled.transaction.rpc_hash() == hash &&
                let Some(tx) = self.pool().get_pooled_transaction_element(*pooled.hash())
            {
                return Ok(Some(tx.encoded_2718().into()))
            }

            self.spawn_blocking_io(move |ref this| {
                Ok(this
                    .provider()
                    .transaction_by_hash(hash)
                    .map_err(Self::Error::from_eth_err)?
                    .map(|tx| tx.encoded_2718().into()))
            })
            .await
        }
    }

    /// Returns the _historical_ transaction and the block it was mined in
    #[expect(clippy::type_complexity)]
    fn historical_transaction_by_hash_at(
        &self,
        hash: B256,
    ) -> impl Future<
        Output = Result<Option<(TransactionSource<ProviderTx<Self::Provider>>, B256)>, Self::Error>,
    > + Send {
        async move {
            match self.transaction_by_hash_at(hash).await? {
                None => Ok(None),
                Some((tx, at)) => Ok(at.as_block_hash().map(|hash| (tx, hash))),
            }
        }
    }

    /// Returns the transaction receipt for the given hash.
    ///
    /// Returns None if the transaction does not exist or is pending
    /// Note: The tx receipt is not available for pending transactions.
    fn transaction_receipt(
        &self,
        hash: B256,
    ) -> impl Future<Output = Result<Option<RpcReceipt<Self::NetworkTypes>>, Self::Error>> + Send
    where
        Self: LoadReceipt,
    {
        async move {
            match self.load_transaction_and_receipt(hash).await? {
                Some((tx, meta, receipt, all_receipts, block)) => self
                    .build_transaction_receipt(tx, meta, receipt, all_receipts, block)
                    .await
                    .map(Some),
                None => Ok(None),
            }
        }
    }

    /// Helper method that loads a transaction and its receipt.
    ///
    /// The returned transaction has its sender already recovered.
    #[expect(clippy::complexity)]
    fn load_transaction_and_receipt(
        &self,
        hash: TxHash,
    ) -> impl Future<
        Output = Result<
            Option<(
                Recovered<ProviderTx<Self::Provider>>,
                TransactionMeta,
                ProviderReceipt<Self::Provider>,
                Option<Arc<Vec<ProviderReceipt<Self::Provider>>>>,
                Option<Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>>,
            )>,
            Self::Error,
        >,
    > + Send
    where
        Self: 'static,
    {
        async move {
            if let Some(cached) = self.cache().get_transaction_by_hash(hash).await &&
                let Some(tx) = cached.recovered_transaction().map(|tx| tx.cloned())
            {
                let meta = cached.transaction_meta(hash);

                // Best case: receipts are also cached.
                if let Some(all_receipts) = cached.receipts.clone() &&
                    let Some(receipt) = all_receipts.get(cached.tx_index).cloned()
                {
                    return Ok(Some((tx, meta, receipt, Some(all_receipts), Some(cached.block))));
                }

                // Block still cached but receipts evicted — fetch via cache since
                // `build_transaction_receipt` needs all receipts for gas accounting
                // anyway.
                if let Some(receipts) = self
                    .cache()
                    .get_receipts(cached.block.hash())
                    .await
                    .map_err(Self::Error::from_eth_err)? &&
                    let Some(receipt) = receipts.get(cached.tx_index).cloned()
                {
                    return Ok(Some((tx, meta, receipt, Some(receipts), Some(cached.block))));
                }
            }

            // Full cache miss — fetch the transaction from provider.
            let Some((tx, meta)) = self
                .spawn_blocking_io(move |this| this.mined_transaction_by_hash_with_meta(hash))
                .await?
            else {
                return Ok(None);
            };

            // Take the receipt from the block's receipts, which `build_transaction_receipt` needs
            // for gas accounting anyway. They are missing if pruned.
            let Some(all_receipts) = self
                .cache()
                .get_receipts(meta.block_hash)
                .await
                .map_err(Self::Error::from_eth_err)?
            else {
                return Ok(None);
            };
            let Some(receipt) = all_receipts.get(meta.index as usize).cloned() else {
                return Ok(None);
            };

            Ok(Some((tx, meta, receipt, Some(all_receipts), None)))
        }
    }

    /// Get transaction by [`BlockId`] and index of transaction within that block.
    ///
    /// Returns `Ok(None)` if the block does not exist, or index is out of range.
    fn transaction_by_block_and_tx_index(
        &self,
        block_id: BlockId,
        index: usize,
    ) -> impl Future<Output = Result<Option<RpcTransaction<Self::NetworkTypes>>, Self::Error>> + Send
    where
        Self: LoadBlock,
    {
        async move {
            if let Some(block) = self.recovered_block(block_id).await? {
                let block_hash = block.hash();
                let block_number = block.number();
                let block_timestamp = block.timestamp();
                let base_fee_per_gas = block.base_fee_per_gas();
                if let Some((signer, tx)) = block.transactions_with_sender().nth(index) {
                    let tx_info = TransactionInfo {
                        hash: Some(*tx.tx_hash()),
                        block_hash: Some(block_hash),
                        block_number: Some(block_number),
                        block_timestamp: Some(block_timestamp),
                        base_fee: base_fee_per_gas,
                        index: Some(index as u64),
                    };

                    return Ok(Some(self.converter().fill_with_excess_blob_gas(
                        tx.clone().with_signer(*signer),
                        tx_info,
                        block.header().excess_blob_gas(),
                    )?))
                }
            }

            Ok(None)
        }
    }

    /// Find a transaction by sender's address and nonce.
    fn get_transaction_by_sender_and_nonce(
        &self,
        sender: Address,
        nonce: u64,
        include_pending: bool,
    ) -> impl Future<Output = Result<Option<RpcTransaction<Self::NetworkTypes>>, Self::Error>> + Send
    where
        Self: LoadBlock + LoadState,
    {
        async move {
            // Check the pool first
            if include_pending &&
                let Some(tx) =
                    RpcNodeCore::pool(self).get_transaction_by_sender_and_nonce(sender, nonce)
            {
                let transaction = tx.transaction.clone_into_consensus();
                return Ok(Some(self.converter().fill_pending(transaction)?));
            }

            // Note: we can't optimize for contracts (account with code) and cannot shortcircuit if
            // the address has code, because with 7702 EOAs can also have code

            let highest = self.transaction_count(sender, None).await?.saturating_to::<u64>();

            // If the nonce is higher or equal to the highest nonce, the transaction is pending or
            // not exists.
            if nonce >= highest {
                return Ok(None);
            }

            let high = self.provider().best_block_number().map_err(Self::Error::from_eth_err)?;

            // Perform a binary search over the block range to find the block in which the sender's
            // nonce reached the requested nonce.
            let num = binary_search::<_, _, Self::Error>(1, high, |mid| async move {
                let mid_nonce =
                    self.transaction_count(sender, Some(mid.into())).await?.saturating_to::<u64>();

                Ok(mid_nonce > nonce)
            })
            .await?;

            let block_id = num.into();
            let Some(block) = self.recovered_block(block_id).await? else {
                return Err(EthApiError::HeaderNotFound(block_id).into())
            };

            let block_hash = block.hash();
            let block_number = block.number();
            let block_timestamp = block.timestamp();
            let base_fee_per_gas = block.base_fee_per_gas();

            // EIP-7702 authorizations can consume the account's nonce without a transaction
            // from that sender, so an existing block may contain no matching transaction.
            block
                .transactions_with_sender()
                .enumerate()
                .find(|(_, (signer, tx))| **signer == sender && (*tx).nonce() == nonce)
                .map(|(index, (signer, tx))| {
                    let tx_info = TransactionInfo {
                        hash: Some(*tx.tx_hash()),
                        block_hash: Some(block_hash),
                        block_number: Some(block_number),
                        block_timestamp: Some(block_timestamp),
                        base_fee: base_fee_per_gas,
                        index: Some(index as u64),
                    };
                    Ok(self.converter().fill_with_excess_blob_gas(
                        tx.clone().with_signer(*signer),
                        tx_info,
                        block.header().excess_blob_gas(),
                    )?)
                })
                .transpose()
        }
    }

    /// Get transaction, as raw bytes, by [`BlockId`] and index of transaction within that block.
    ///
    /// Returns `Ok(None)` if the block does not exist, or index is out of range.
    fn raw_transaction_by_block_and_tx_index(
        &self,
        block_id: BlockId,
        index: usize,
    ) -> impl Future<Output = Result<Option<Bytes>, Self::Error>> + Send
    where
        Self: LoadBlock,
    {
        async move {
            if let Some(block) = self.recovered_block(block_id).await? &&
                let Some(tx) = block.body().transactions().get(index)
            {
                return Ok(Some(tx.encoded_2718().into()))
            }

            Ok(None)
        }
    }

    /// Signs transaction with a matching signer, if any and submits the transaction to the pool.
    /// Returns the hash of the signed transaction.
    ///
    /// Rejects requests that mix legacy and EIP-1559 fee fields.
    fn send_transaction_request(
        &self,
        mut request: RpcTxReq<Self::NetworkTypes>,
    ) -> impl Future<Output = Result<B256, Self::Error>> + Send
    where
        Self: EthApiSpec + EstimateCall + LoadFee,
    {
        async move {
            ensure_no_conflicting_fee_fields(request.as_ref())?;

            let from = match request.as_ref().from() {
                Some(from) => from,
                None => return Err(SignError::NoAccount.into_eth_err()),
            };

            let signer = self.find_signer(&from)?;

            // Held until the pool insert below, so a concurrent request from this account reads
            // the pool only after this transaction is in it.
            let _nonce_guard = match signer.nonce_lock() {
                Some(lock) if request.as_ref().nonce().is_none() => Some(lock.lock_owned().await),
                _ => None,
            };

            let automatic_frame_nonce = request.as_ref().preferred_type().is_eip8141() &&
                request.as_ref().nonce().is_none();
            if request.as_ref().preferred_type().is_eip8141() {
                // Immediate submission requires the current nonce. Insertion below also checks
                // for transactions admitted or withdrawn while the request is being signed.
                if request.as_ref().nonce().is_none() &&
                    let Some(frames) = &request.as_ref().frames &&
                    !has_signed_frame_proofs(frames)
                {
                    let nonce = self.transaction_count(from, None).await?.saturating_to::<u64>();
                    if self.pool().get_transaction_by_sender_and_nonce(from, nonce).is_some() {
                        return Err(EthApiError::InvalidParams(
                            "specify the nonce to replace the sender's pending transaction".into(),
                        )
                        .into())
                    }
                    request.as_mut().set_nonce(nonce);
                }
                request = self.fill_frame_request(request).await?;
            } else {
                // set nonce if not already set before
                if request.as_ref().nonce().is_none() {
                    let nonce = self.next_available_nonce_for(&request).await?;
                    request.as_mut().set_nonce(nonce);
                }

                self.set_chain_id(request.as_mut())?;

                // set fee defaults if not already set before, same as `fill_transaction`
                if request.as_ref().gas_price().is_none() {
                    let tip = if let Some(tip) = request.as_ref().max_priority_fee_per_gas() {
                        tip
                    } else {
                        let tip = self.suggested_priority_fee().await?.to::<u128>();
                        request.as_mut().set_max_priority_fee_per_gas(tip);
                        tip
                    };
                    if request.as_ref().max_fee_per_gas().is_none() {
                        let header =
                            self.provider().latest_header().map_err(Self::Error::from_eth_err)?;
                        let base_fee =
                            header.and_then(|h| h.base_fee_per_gas()).unwrap_or_default();
                        request.as_mut().set_max_fee_per_gas(base_fee as u128 * 2 + tip);
                    }
                }

                if request.as_ref().gas_limit().is_none() {
                    let estimated_gas = self
                        .estimate_gas_at(
                            request.clone(),
                            BlockId::pending(),
                            EvmOverrides::default(),
                        )
                        .await?;
                    request.as_mut().set_gas_limit(estimated_gas.to());
                }
            }

            let transaction = self.sign_request(&from, request).await?.with_signer(from);

            let pool_transaction =
                <<Self as RpcNodeCore>::Pool as TransactionPool>::Transaction::try_from_consensus(
                    transaction,
                )
                .map_err(|e| {
                    Self::Error::from_eth_err(TransactionConversionError::Other(e.to_string()))
                })?;

            // submit the transaction to the pool with a `Local` origin
            let hash = *pool_transaction.rpc_hash();
            if automatic_frame_nonce {
                self.pool()
                    .add_transaction_without_replacement(TransactionOrigin::Local, pool_transaction)
                    .await
                    .map_err(Self::Error::from_eth_err)?;
            } else {
                self.pool()
                    .add_transaction(TransactionOrigin::Local, pool_transaction)
                    .await
                    .map_err(Self::Error::from_eth_err)?;
            }

            Ok(hash)
        }
    }

    /// Fills frame-specific defaults without changing fields covered by supplied proofs.
    fn fill_frame_request(
        &self,
        mut request: RpcTxReq<Self::NetworkTypes>,
    ) -> impl Future<Output = Result<RpcTxReq<Self::NetworkTypes>, Self::Error>> + Send
    where
        Self: EthApiSpec + EstimateCall + LoadFee,
    {
        async move {
            reth_rpc_convert::normalize_frame_request(request.as_mut())
                .map_err(Self::Error::from_eth_err)?;
            if request.as_ref().from.is_none() {
                return Err(EthApiError::InvalidParams(
                    "frame transactions require a sender before filling".into(),
                )
                .into());
            }
            if request.as_ref().frames.is_none() {
                return Err(EthApiError::InvalidParams(
                    "frame transactions require frames with execution and state gas limits".into(),
                )
                .into());
            }

            let has_proofs =
                has_signed_frame_proofs(request.as_ref().frames.as_deref().unwrap_or_default());
            if has_proofs &&
                (request.as_ref().chain_id().is_none() ||
                    request.as_ref().nonce().is_none() ||
                    request.as_ref().complete_8141().is_err())
            {
                return Err(EthApiError::InvalidParams(
                        "signed frame transactions must include their sender, nonce, chainId, frames, and fees before filling"
                            .into(),
                    )
                    .into());
            }

            let chain_id = self.chain_id();
            if let Some(request_chain_id) = request.as_ref().chain_id() &&
                request_chain_id != chain_id.to::<u64>()
            {
                return Err(EthApiError::InvalidParams(format!(
                    "chainId does not match node's (have={request_chain_id}, want={})",
                    chain_id.to::<u64>()
                ))
                .into());
            }
            if request.as_ref().chain_id().is_none() {
                request.as_mut().set_chain_id(chain_id.to());
            }

            if request.as_ref().nonce_keys.is_none() {
                request.as_mut().nonce_keys = Some(vec![]);
            }
            if request.as_ref().nonce().is_none() {
                let nonce = self.next_available_nonce_for(&request).await?;
                request.as_mut().set_nonce(nonce);
            }

            let needs_budget = request.as_ref().max_fee.is_none();
            if request.as_ref().frame_priority_fee().is_none() {
                request.as_mut().set_max_priority_fee_per_gas(
                    self.suggested_priority_fee().await?.to::<u128>(),
                );
            }
            if needs_budget {
                request.as_mut().max_fee = Some(MAX_FRAME_FEE);
            }

            request = self
                .fill_frame_gas_at(request, BlockId::pending(), EvmOverrides::default())
                .await?;
            if needs_budget {
                let (evm_env, _) = self.evm_env_at(BlockId::pending()).await?;
                let preview = self.converter().tx_env(request.clone(), &evm_env)?;
                // Built-in witnesses are filled after this unsigned request is returned.
                let max_gas = frame_gas_with_proofs(
                    preview.frame_transaction().ok_or_else(|| {
                        EthApiError::EvmCustom("missing frame transaction".into())
                    })?,
                    evm_env.version(),
                )
                .map_err(Self::Error::from_eth_err)?
                .maximum;
                let header = self.provider().latest_header().map_err(Self::Error::from_eth_err)?;
                let base_fee = header.and_then(|h| h.base_fee_per_gas()).unwrap_or_default();
                let tip = request.as_ref().frame_priority_fee().unwrap_or_default();
                let blob_gas = request
                    .as_ref()
                    .blob_versioned_hashes
                    .as_ref()
                    .map_or(0, |hashes| hashes.len() as u64 * DATA_GAS_PER_BLOB);
                let blob_fee =
                    if blob_gas == 0 { U256::ZERO } else { self.blob_base_fee().await? };
                request.as_mut().max_fee = Some(
                    U256::from(max_gas)
                        .saturating_mul((U256::from(base_fee) * U256::from(2)).saturating_add(tip))
                        .saturating_add(
                            U256::from(blob_gas)
                                .saturating_mul(blob_fee)
                                .saturating_mul(U256::from(2)),
                        )
                        .min(MAX_FRAME_FEE),
                );
            }
            Ok(request)
        }
    }

    /// Fills the defaults on a given unsigned transaction.
    ///
    /// Rejects requests that mix legacy and EIP-1559 fee fields.
    fn fill_transaction(
        &self,
        mut request: RpcTxReq<Self::NetworkTypes>,
    ) -> impl Future<Output = Result<FillTransaction<TxTy<Self::Primitives>>, Self::Error>> + Send
    where
        Self: EthApiSpec + EstimateCall + LoadFee,
    {
        async move {
            if request.as_ref().preferred_type().is_eip8141() {
                let request = self.fill_frame_request(request).await?;
                let tx = self.converter().build_simulate_v1_transaction(request)?;
                let raw = tx.encoded_2718().into();
                return Ok(FillTransaction { raw, tx });
            }
            ensure_no_conflicting_fee_fields(request.as_ref())?;

            if request.as_ref().value().is_none() {
                request.as_mut().set_value(U256::ZERO);
            }

            if request.as_ref().nonce().is_none() {
                let nonce = self.next_available_nonce_for(&request).await?;
                request.as_mut().set_nonce(nonce);
            }

            self.set_chain_id(request.as_mut())?;

            if request.as_ref().has_eip4844_fields() &&
                request.as_ref().max_fee_per_blob_gas().is_none()
            {
                let blob_fee = self.blob_base_fee().await?;
                request.as_mut().set_max_fee_per_blob_gas(blob_fee.to());
            }

            // Use `sidecar.is_some()` instead of `blob_sidecar().is_some()` to handle
            // both EIP-4844 (v0) and EIP-7594 (v1) sidecar formats
            if request.as_ref().sidecar.is_some() &&
                request.as_ref().blob_versioned_hashes.is_none()
            {
                request.as_mut().populate_blob_hashes();
            }

            if request.as_ref().gas_limit().is_none() {
                let estimated_gas = self
                    .estimate_gas_at(request.clone(), BlockId::pending(), EvmOverrides::default())
                    .await?;
                request.as_mut().set_gas_limit(estimated_gas.to());
            }

            if request.as_ref().gas_price().is_none() {
                let tip = if let Some(tip) = request.as_ref().max_priority_fee_per_gas() {
                    tip
                } else {
                    let tip = self.suggested_priority_fee().await?.to::<u128>();
                    request.as_mut().set_max_priority_fee_per_gas(tip);
                    tip
                };
                if request.as_ref().max_fee_per_gas().is_none() {
                    let header =
                        self.provider().latest_header().map_err(Self::Error::from_eth_err)?;
                    let base_fee = header.and_then(|h| h.base_fee_per_gas()).unwrap_or_default();
                    // Use `2 * base_fee` as headroom, matching go-ethereum's
                    // `setLondonFeeDefaults`, so the transaction does not
                    // become invalid if the base fee rises before it is
                    // included. This does not increase the effective price the sender pays:
                    // `max_fee_per_gas` is only an upper bound and the sender still pays
                    // `base_fee + min(tip, max_fee_per_gas - base_fee)`.
                    request.as_mut().set_max_fee_per_gas(base_fee as u128 * 2 + tip);
                }
            }

            let tx = self.converter().build_simulate_v1_transaction(request)?;

            let raw = tx.encoded_2718().into();

            Ok(FillTransaction { raw, tx })
        }
    }

    /// Signs a transaction, with configured signers.
    fn sign_request(
        &self,
        from: &Address,
        txn: RpcTxReq<Self::NetworkTypes>,
    ) -> impl Future<Output = Result<ProviderTx<Self::Provider>, Self::Error>> + Send {
        async move {
            self.find_signer(from)?
                .sign_transaction(txn, from)
                .await
                .map_err(Self::Error::from_eth_err)
        }
    }

    /// Signs given message. Returns the signature.
    fn sign(
        &self,
        account: Address,
        message: Bytes,
    ) -> impl Future<Output = Result<Bytes, Self::Error>> + Send {
        async move {
            Ok(self
                .find_signer(&account)?
                .sign(account, &message)
                .await
                .map_err(Self::Error::from_eth_err)?
                .as_bytes()
                .into())
        }
    }

    /// Signs a transaction request for the node's chain using the given account.
    /// Returns the EIP-2718 encoded signed transaction.
    ///
    /// Rejects requests that specify a different chain ID, mix legacy and EIP-1559 fee fields,
    /// or contain non-canonical outer fields for frame transactions.
    fn sign_transaction(
        &self,
        mut request: RpcTxReq<Self::NetworkTypes>,
    ) -> impl Future<Output = Result<Bytes, Self::Error>> + Send {
        async move {
            ensure_no_conflicting_fee_fields(request.as_ref())?;

            let from = match request.as_ref().from() {
                Some(from) => from,
                None => return Err(SignError::NoAccount.into_eth_err()),
            };

            if request.as_ref().preferred_type().is_eip8141() {
                reth_rpc_convert::ensure_frame_request_fields(request.as_ref())
                    .map_err(Self::Error::from_eth_err)?;
            }
            self.set_chain_id(request.as_mut())?;
            Ok(self.sign_request(&from, request).await?.encoded_2718().into())
        }
    }

    /// Encodes and signs the typed data according EIP-712. Payload must implement Eip712 trait.
    fn sign_typed_data(&self, data: &TypedData, account: Address) -> Result<Bytes, Self::Error> {
        Ok(self
            .find_signer(&account)?
            .sign_typed_data(account, data)
            .map_err(Self::Error::from_eth_err)?
            .as_bytes()
            .into())
    }

    /// Returns the signer for the given account, if found in configured signers.
    #[expect(clippy::type_complexity)]
    fn find_signer(
        &self,
        account: &Address,
    ) -> Result<
        Box<dyn EthSigner<ProviderTx<Self::Provider>, RpcTxReq<Self::NetworkTypes>> + 'static>,
        Self::Error,
    > {
        self.signers()
            .read()
            .iter()
            .find(|signer| signer.is_signer_for(account))
            .map(|signer| dyn_clone::clone_box(&**signer))
            .ok_or_else(|| SignError::NoAccount.into_eth_err())
    }

    /// Applies the node's chain ID to the request.
    ///
    /// Rejects an explicit mismatch, as in geth's `setDefaults`.
    fn set_chain_id(&self, request: &mut TransactionRequest) -> Result<(), Self::Error> {
        let chain_id = self.network().chain_id();
        let requested = *request.chain_id.get_or_insert(chain_id);
        if requested != chain_id {
            return Err(EthApiError::InvalidParams(format!(
                "chainId does not match node's (have={requested}, want={chain_id})"
            ))
            .into())
        }
        Ok(())
    }
}

/// Loads a transaction from database.
///
/// Behaviour shared by several `eth_` RPC methods, not exclusive to `eth_` transactions RPC
/// methods.
pub trait LoadTransaction: SpawnBlocking + FullEthApiTypes + RpcNodeCoreExt {
    /// Decodes and recovers a raw transaction, sharing sender recovery when configured.
    fn recover_raw_transaction<T: SignedTransaction>(&self, tx: &[u8]) -> EthResult<Recovered<T>> {
        let transaction = decode_raw_transaction::<T>(tx)?;
        let signer = match self.eth_api_settings().sender_recovery_cache.as_ref() {
            Some(cache) => cache.recover(&transaction),
            None => transaction.try_recover(),
        }
        .map_err(|_| EthApiError::InvalidTransactionSignature)?;
        Ok(Recovered::new_unchecked(transaction, signer))
    }

    /// Decodes and recovers raw transactions in order, stopping at the first error.
    ///
    /// Uses [`Self::recover_raw_transaction`] to share sender recovery when configured.
    fn recover_raw_transactions<T: SignedTransaction>(
        &self,
        txs: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> EthResult<Vec<Recovered<T>>> {
        txs.into_iter().map(|tx| self.recover_raw_transaction(tx.as_ref())).collect()
    }

    /// Decodes and recovers a raw transaction in the pool's pooled format.
    ///
    /// Used by RPC methods that execute raw transactions a client could also submit to the pool,
    /// such as `eth_callBundle`, `mev_simBundle` and `trace_rawTransaction`. The default delegates
    /// to [`Self::recover_raw_transaction`]; implementations can override it to customize decoding
    /// or recovery for their pooled transaction type.
    fn recover_raw_pooled_transaction(
        &self,
        tx: &[u8],
    ) -> EthResult<Recovered<PoolPooledTx<Self::Pool>>> {
        self.recover_raw_transaction(tx)
    }

    /// Recovers the sender of a mined transaction, reusing a cached sender when configured.
    ///
    /// Mined transactions can predate EIP-2, so recovery does not reject high-s signatures. A
    /// sender recovered on a cache miss is not cached: lookups of mined transactions rarely
    /// repeat, and caching them would evict senders that ingress and payload execution still need.
    fn recover_mined_transaction<T: SignedTransaction>(&self, tx: T) -> EthResult<Recovered<T>> {
        let cached = self
            .eth_api_settings()
            .sender_recovery_cache
            .as_ref()
            .and_then(|cache| cache.get(tx.tx_hash()));
        let signer = match cached {
            Some(signer) => signer,
            None => tx
                .recover_signer_unchecked()
                .map_err(|_| EthApiError::InvalidTransactionSignature)?,
        };
        Ok(Recovered::new_unchecked(tx, signer))
    }

    /// Returns the mined transaction with the given hash and the metadata of its block.
    ///
    /// Uses the stored sender, and falls back to [`Self::recover_mined_transaction`] if senders are
    /// pruned. Reads from the provider, so this must run on a blocking task.
    ///
    /// Returns `Ok(None)` if the transaction was not found.
    #[expect(clippy::type_complexity)]
    fn mined_transaction_by_hash_with_meta(
        &self,
        hash: TxHash,
    ) -> Result<Option<(Recovered<ProviderTx<Self::Provider>>, TransactionMeta)>, Self::Error> {
        let Some((tx, meta, signer)) = self
            .provider()
            .transaction_by_hash_with_meta_and_sender(hash)
            .map_err(Self::Error::from_eth_err)?
        else {
            return Ok(None)
        };
        let tx = match signer {
            Some(signer) => tx.with_signer(signer),
            None => self.recover_mined_transaction(tx).map_err(Self::Error::from_eth_err)?,
        };
        Ok(Some((tx, meta)))
    }

    /// Returns the transaction by hash.
    ///
    /// Checks the pool and state.
    ///
    /// Returns `Ok(None)` if no matching transaction was found.
    #[expect(clippy::complexity)]
    fn transaction_by_hash(
        &self,
        hash: B256,
    ) -> impl Future<
        Output = Result<Option<TransactionSource<ProviderTx<Self::Provider>>>, Self::Error>,
    > + Send {
        async move {
            // First, try the RPC cache
            if let Some(cached) = self.cache().get_transaction_by_hash(hash).await &&
                let Some(source) = cached.to_transaction_source()
            {
                return Ok(Some(source));
            }

            // Cache miss - try to find the transaction on disk
            if let Some((transaction, meta)) = self
                .spawn_blocking_io(move |this| this.mined_transaction_by_hash_with_meta(hash))
                .await?
            {
                return Ok(Some(TransactionSource::Block {
                    transaction,
                    index: meta.index,
                    block_hash: meta.block_hash,
                    block_number: meta.block_number,
                    block_timestamp: meta.timestamp,
                    base_fee: meta.base_fee,
                    excess_blob_gas: meta.excess_blob_gas,
                }));
            }

            // tx not found on disk, check pool
            if let Some(tx) = self.pool().get(&hash) &&
                *tx.transaction.rpc_hash() == hash
            {
                return Ok(Some(TransactionSource::Pool(
                    tx.transaction.clone_into_consensus().into(),
                )));
            }

            Ok(None)
        }
    }

    /// Returns the transaction by including its corresponding [`BlockId`].
    ///
    /// Note: this supports pending transactions
    #[expect(clippy::type_complexity)]
    fn transaction_by_hash_at(
        &self,
        transaction_hash: B256,
    ) -> impl Future<
        Output = Result<
            Option<(TransactionSource<ProviderTx<Self::Provider>>, BlockId)>,
            Self::Error,
        >,
    > + Send {
        async move {
            Ok(self.transaction_by_hash(transaction_hash).await?.map(|tx| match tx {
                tx @ TransactionSource::Pool(_) => (tx, BlockId::pending()),
                tx @ TransactionSource::Block { block_hash, .. } => (tx, BlockId::hash(block_hash)),
            }))
        }
    }

    /// Fetches the transaction and the transaction's block
    #[expect(clippy::type_complexity)]
    fn transaction_and_block(
        &self,
        hash: B256,
    ) -> impl Future<
        Output = Result<
            Option<(
                TransactionSource<ProviderTx<Self::Provider>>,
                Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>,
            )>,
            Self::Error,
        >,
    > + Send {
        async move {
            Ok(self
                .transaction_and_block_and_maybe_bal(hash)
                .await?
                .map(|(transaction, block, _)| (transaction, block)))
        }
    }

    /// Fetches the transaction and the transaction's block, together with the block's cached
    /// block access list, if any.
    ///
    /// The BAL is only returned if it is already cached, it is never fetched from the BAL store.
    #[expect(clippy::type_complexity)]
    fn transaction_and_block_and_maybe_bal(
        &self,
        hash: B256,
    ) -> impl Future<
        Output = Result<
            Option<(
                TransactionSource<ProviderTx<Self::Provider>>,
                Arc<RecoveredBlock<ProviderBlock<Self::Provider>>>,
                Option<Arc<DecodedBal<Arc<EvmBal>>>>,
            )>,
            Self::Error,
        >,
    > + Send {
        async move {
            let (transaction, at) = match self.transaction_by_hash_at(hash).await? {
                None => return Ok(None),
                Some(res) => res,
            };

            // Note: this is always either hash or pending
            let block_hash = match at {
                BlockId::Hash(hash) => hash.block_hash,
                _ => return Ok(None),
            };
            let block_and_bal = self
                .cache()
                .get_recovered_block_and_maybe_bal(block_hash)
                .await
                .map_err(Self::Error::from_eth_err)?;
            Ok(block_and_bal.map(|(block, bal)| (transaction, block, bal)))
        }
    }
}

/// Rejects legacy gas prices combined with EIP-1559 fee fields before transaction construction.
const fn ensure_no_conflicting_fee_fields(request: &TransactionRequest) -> EthResult<()> {
    if request.gas_price.is_some() && request.has_eip1559_fields() {
        return Err(EthApiError::ConflictingFeeFieldsInRequest)
    }
    Ok(())
}
