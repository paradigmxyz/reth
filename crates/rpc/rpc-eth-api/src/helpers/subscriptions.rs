//! Streams subscriptions providers for `eth_subscribe`.

use crate::{EthApiTypes, RpcConvert, RpcLog, RpcNodeCore, RpcReceipt};
use alloy_consensus::{transaction::TxHashRef, BlockHeader, TxReceipt};
use alloy_primitives::map::B256Set;
use alloy_rpc_types_eth::{pubsub::TransactionReceiptsParams, Filter};
use futures::StreamExt;
use reth_chain_state::{CanonStateNotificationStream, CanonStateSubscriptions};
use reth_primitives_traits::{BlockBody, TransactionMeta};
use reth_rpc_convert::{transaction::ConvertReceiptInput, RpcHeader};
use reth_rpc_eth_types::logs_utils;
use tracing::error;

/// Provides streams subscriptions for `eth_subscribe`.
///
/// Override the default methods to inject additional data sources (e.g. flashblocks).
/// Register upstream listeners before returning the stream so they can receive events
/// immediately after acknowledgement, even before the first poll.
pub trait EthSubscriptions:
    RpcNodeCore + EthApiTypes<RpcConvert: RpcConvert<Primitives = Self::Primitives>>
{
    /// Returns a stream that yields matching logs from canonical chain updates.
    fn log_stream(
        &self,
        filter: Filter,
    ) -> impl futures::Stream<Item = RpcLog<Self::NetworkTypes>> + Send + Unpin {
        let converter = self.converter();
        self.rpc_canonical_state_stream().flat_map(move |canon_state| {
            let reverted_chains = canon_state.reverted();
            let committed_chain = canon_state.committed();
            let reverted = reverted_chains.iter().flat_map(|chain| {
                chain.blocks_and_receipts().map(|(block, receipts)| (block, receipts, true))
            });
            let committed = committed_chain
                .blocks_and_receipts()
                .map(|(block, receipts)| (block, receipts, false));
            let mut all_logs = Vec::new();

            for (block, receipts, removed) in reverted.chain(committed) {
                if !filter.matches_bloom(block.logs_bloom()) {
                    continue
                }

                // Keep the same bounds as zipping recovered transactions with receipts.
                let transactions = block.body().transactions();
                let len = receipts.len().min(transactions.len()).min(block.senders().len());
                let start = all_logs.len();
                if let Err(err) = logs_utils::append_matching_block_logs_with(
                    &mut all_logs,
                    converter,
                    &filter,
                    block.sealed_header(),
                    &receipts[..len],
                    removed,
                    |idx| Ok(Some(*transactions[idx].tx_hash())),
                ) {
                    // Discard only the failed block, keeping earlier blocks in this update.
                    all_logs.truncate(start);
                    error!(target = "rpc", %err, "Failed to convert logs");
                }
            }

            futures::stream::iter(all_logs)
        })
    }

    /// Returns a stream that yields new block headers from canonical chain updates.
    fn header_stream(
        &self,
    ) -> impl futures::Stream<Item = RpcHeader<Self::NetworkTypes>> + Send + Unpin {
        let converter = self.converter();
        self.rpc_canonical_state_stream().flat_map(move |new_chain| {
            let headers = new_chain
                .committed()
                .blocks_iter()
                .filter_map(|block| {
                    match converter
                        .convert_header(block.clone_sealed_header(), Some(block.rlp_length()))
                    {
                        Ok(header) => Some(header),
                        Err(err) => {
                            error!(target = "rpc", %err, "Failed to convert header");
                            None
                        }
                    }
                })
                .collect::<Vec<_>>();
            futures::stream::iter(headers)
        })
    }

    /// Returns a stream that yields matching transaction receipts from canonical chain updates.
    fn transaction_receipts_stream(
        &self,
        filter: TransactionReceiptsParams,
    ) -> impl futures::Stream<Item = Vec<RpcReceipt<Self::NetworkTypes>>> + Send + Unpin {
        let converter = self.converter();
        // A set keeps per-block matching linear in the block transactions, not the filter size.
        let hashes = filter
            .transaction_hashes
            .filter(|hashes| !hashes.is_empty())
            .map(|hashes| hashes.into_iter().collect::<B256Set>());
        self.rpc_canonical_state_stream().flat_map(move |new_chain| {
            let results: Vec<_> = new_chain
                .committed()
                .blocks_and_receipts()
                .filter_map(|(block, receipts)| {
                    let block_hash = block.hash();
                    let block_number = block.number();
                    let base_fee = block.base_fee_per_gas();
                    let excess_blob_gas = block.excess_blob_gas();
                    let timestamp = block.timestamp();

                    let mut gas_used: u64 = 0;
                    let mut next_log_index: usize = 0;

                    let inputs: Vec<_> = block
                        .transactions_recovered()
                        .zip(receipts.iter())
                        .enumerate()
                        .filter_map(|(idx, (tx, receipt))| {
                            let gas_used_before = gas_used;
                            let next_log_index_before = next_log_index;
                            let cumulative_gas_used = receipt.cumulative_gas_used();

                            gas_used = cumulative_gas_used;
                            next_log_index += receipt.logs().len();

                            let matches =
                                hashes.as_ref().is_none_or(|hashes| hashes.contains(tx.tx_hash()));

                            matches.then(|| ConvertReceiptInput {
                                tx,
                                gas_used: cumulative_gas_used - gas_used_before,
                                next_log_index: next_log_index_before,
                                meta: TransactionMeta {
                                    tx_hash: *tx.tx_hash(),
                                    index: idx as u64,
                                    block_hash,
                                    block_number,
                                    base_fee,
                                    excess_blob_gas,
                                    timestamp,
                                },
                                receipt: receipt.clone(),
                            })
                        })
                        .collect();

                    if inputs.is_empty() {
                        return None;
                    }

                    match converter.convert_receipts_with_block(inputs, block) {
                        Ok(rpc_receipts) => Some(rpc_receipts),
                        Err(err) => {
                            error!(target = "rpc", %err, "Failed to convert receipts");
                            None
                        }
                    }
                })
                .collect();

            futures::stream::iter(results)
        })
    }

    /// Returns the canonical state stream for pubsub.
    ///
    /// Implementations can share an upstream listener across subscriptions. The listener must be
    /// attached before this method returns so it can receive updates before the first poll. A type
    /// that wraps another implementation forwards to it to keep its shared listener.
    fn rpc_canonical_state_stream(&self) -> CanonStateNotificationStream<Self::Primitives> {
        self.provider().canonical_state_stream()
    }
}
