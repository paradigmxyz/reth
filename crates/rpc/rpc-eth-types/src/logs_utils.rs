//! Helper functions for `reth_rpc_eth_api::EthFilterApiServer` implementation.
//!
//! Log parsing for building filter.

use crate::EthApiError;
use alloy_consensus::{transaction::TxHashRef, BlockHeader, TxReceipt};
use alloy_primitives::TxHash;
use alloy_rpc_types_eth::{Log, LogFilterMatcher};
use jsonrpsee_types::ErrorObject;
use reth_chainspec::ChainInfo;
use reth_errors::ProviderError;
use reth_primitives_traits::{
    BlockBody, NodePrimitives, RecoveredBlock, SealedHeaderFor, SignedTransaction,
};
use reth_rpc_convert::{RpcConvert, RpcLog};
use reth_storage_api::{BlockReader, ProviderBlock};
use std::sync::Arc;
use thiserror::Error;

/// Returns all matching and converted logs of a block's receipts when the transaction hashes are
/// known. Pass a prepared matcher to reuse its address and topic constraints across blocks.
pub fn matching_block_logs_with_tx_hashes<'a, 'f, I, R, C>(
    converter: &C,
    filter: impl Into<LogFilterMatcher<'f>>,
    header: &SealedHeaderFor<C::Primitives>,
    tx_hashes_and_receipts: I,
    removed: bool,
) -> Result<Vec<RpcLog<C::Network>>, C::Error>
where
    I: IntoIterator<Item = (TxHash, &'a R)>,
    R: TxReceipt<Log = alloy_primitives::Log> + 'a,
    C: RpcConvert<Primitives: NodePrimitives<Receipt = R>>,
{
    let matcher = filter.into();
    let block_num_hash = header.num_hash();
    if !matcher.filter().matches_block(&block_num_hash) {
        return Ok(vec![])
    }

    // An empty address/topic set matches any bloom, so this can only skip blocks that have no
    // matching logs.
    if !matcher.filter().matches_bloom(header.logs_bloom()) {
        return Ok(vec![])
    }

    let mut all_logs = Vec::new();
    // Tracks the index of a log in the entire block.
    let mut log_index: u64 = 0;

    // Iterate over transaction hashes and receipts and append matching logs.
    for (receipt_idx, (tx_hash, receipt)) in tx_hashes_and_receipts.into_iter().enumerate() {
        for log in receipt.logs() {
            if matcher.matches(log) {
                let log = Log {
                    inner: log.clone(),
                    block_hash: Some(block_num_hash.hash),
                    block_number: Some(block_num_hash.number),
                    transaction_hash: Some(tx_hash),
                    // The transaction and receipt index is always the same.
                    transaction_index: Some(receipt_idx as u64),
                    log_index: Some(log_index),
                    removed,
                    block_timestamp: Some(header.timestamp()),
                };
                all_logs.push(converter.convert_log(log, receipt, header)?);
            }
            log_index += 1;
        }
    }
    Ok(all_logs)
}

/// Helper enum to fetch a transaction either from a block or from the provider.
#[derive(Debug)]
pub enum ProviderOrBlock<'a, P: BlockReader> {
    /// Provider
    Provider(&'a P),
    /// [`RecoveredBlock`]
    Block(Arc<RecoveredBlock<ProviderBlock<P>>>),
}

/// Appends all matching and converted logs of a block's receipts.
/// If the log matches, look up the corresponding transaction hash. Pass a prepared matcher
/// when scanning multiple blocks with the same filter.
///
/// Returns the total length in bytes of the topics and data of the appended logs.
pub fn append_matching_block_logs<'f, P, C>(
    all_logs: &mut Vec<RpcLog<C::Network>>,
    converter: &C,
    provider_or_block: ProviderOrBlock<'_, P>,
    filter: impl Into<LogFilterMatcher<'f>>,
    header: &SealedHeaderFor<C::Primitives>,
    receipts: &[P::Receipt],
    removed: bool,
) -> Result<usize, EthApiError>
where
    P: BlockReader<Transaction: SignedTransaction>,
    C: RpcConvert<Primitives: NodePrimitives<Block = ProviderBlock<P>, Receipt = P::Receipt>>,
{
    let block_number = header.number();

    // Lazy loaded number of the first transaction in the block.
    // This is useful for blocks with multiple matching logs because it
    // prevents re-querying the block body indices.
    let mut loaded_first_tx_num = None;

    append_matching_block_logs_with(
        all_logs,
        converter,
        filter,
        header,
        receipts,
        removed,
        |receipt_idx| match &provider_or_block {
            ProviderOrBlock::Block(block) => {
                Ok(block.body().transactions().get(receipt_idx).map(|t| *t.tx_hash()))
            }
            ProviderOrBlock::Provider(provider) => {
                let first_tx_num = match loaded_first_tx_num {
                    Some(num) => num,
                    None => {
                        let block_body_indices = provider
                            .block_body_indices(block_number)?
                            .ok_or(ProviderError::BlockBodyIndicesNotFound(block_number))?;
                        loaded_first_tx_num = Some(block_body_indices.first_tx_num);
                        block_body_indices.first_tx_num
                    }
                };

                // This is safe because Transactions and Receipts have the same
                // keys.
                let transaction_id = first_tx_num + receipt_idx as u64;
                let transaction = provider
                    .transaction_by_id(transaction_id)?
                    .ok_or_else(|| ProviderError::TransactionNotFound(transaction_id.into()))?;

                Ok(Some(*transaction.tx_hash()))
            }
        },
    )
}

/// Appends all matching and converted logs of a block's receipts, looking up the transaction hash
/// of a receipt with a matching log through `tx_hash`. A prepared matcher can be reused across
/// calls.
///
/// `tx_hash` is called with the index of the receipt in the block on the first matching log of the
/// receipt, and again on its next matching log only if it returned `None`.
///
/// Returns the total length in bytes of the topics and data of the appended logs.
pub fn append_matching_block_logs_with<'f, R, C, F>(
    all_logs: &mut Vec<RpcLog<C::Network>>,
    converter: &C,
    filter: impl Into<LogFilterMatcher<'f>>,
    header: &SealedHeaderFor<C::Primitives>,
    receipts: &[R],
    removed: bool,
    mut tx_hash: F,
) -> Result<usize, EthApiError>
where
    R: TxReceipt<Log = alloy_primitives::Log>,
    C: RpcConvert<Primitives: NodePrimitives<Receipt = R>>,
    F: FnMut(usize) -> Result<Option<TxHash>, EthApiError>,
{
    let matcher = filter.into();
    let block_num_hash = header.num_hash();
    if !matcher.filter().matches_block(&block_num_hash) {
        return Ok(0);
    }

    // Tracks the index of a log in the entire block.
    let mut log_index: u64 = 0;

    let mut payload_len = 0;

    // Iterate over receipts and append matching logs.
    for (receipt_idx, receipt) in receipts.iter().enumerate() {
        // The transaction hash of the current receipt.
        let mut transaction_hash = None;

        for log in receipt.logs() {
            if matcher.matches(log) {
                // if this is the first match in the receipt's logs, look up the transaction hash
                if transaction_hash.is_none() {
                    transaction_hash = tx_hash(receipt_idx)?;
                }

                payload_len += size_of_val(log.topics()) + log.data.data.len();
                let log = Log {
                    inner: log.clone(),
                    block_hash: Some(block_num_hash.hash),
                    block_number: Some(block_num_hash.number),
                    transaction_hash,
                    // The transaction and receipt index is always the same.
                    transaction_index: Some(receipt_idx as u64),
                    log_index: Some(log_index),
                    removed,
                    block_timestamp: Some(header.timestamp()),
                };
                let log = converter
                    .convert_log(log, receipt, header)
                    .map_err(|err| EthApiError::other(Into::<ErrorObject<'static>>::into(err)))?;
                all_logs.push(log);
            }
            log_index += 1;
        }
    }

    Ok(payload_len)
}

/// Computes the block range based on the filter range and current block numbers.
///
/// Returns an error for invalid ranges rather than silently clamping values.
pub fn get_filter_block_range(
    from_block: Option<u64>,
    to_block: Option<u64>,
    start_block: u64,
    info: ChainInfo,
) -> Result<(u64, u64), FilterBlockRangeError> {
    let from_block_number = from_block.unwrap_or(start_block);
    let to_block_number = to_block.unwrap_or(info.best_number);

    // from > to is an invalid range
    if from_block_number > to_block_number {
        return Err(FilterBlockRangeError::InvalidBlockRange);
    }

    // we cannot query blocks that don't exist yet
    if to_block_number > info.best_number {
        return Err(FilterBlockRangeError::BlockRangeExceedsHead {
            requested: to_block_number,
            head: info.best_number,
        });
    }

    Ok((from_block_number, to_block_number))
}

/// Errors for filter block range validation.
///
/// See also <https://github.com/ethereum/go-ethereum/blob/master/eth/filters/filter.go#L224-L230>.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum FilterBlockRangeError {
    /// `from_block > to_block`
    #[error("invalid block range params")]
    InvalidBlockRange,
    /// Block range extends beyond current head
    #[error("block range extends beyond current head block: requested {requested}, head {head}")]
    BlockRangeExceedsHead {
        /// The requested `toBlock` number
        requested: u64,
        /// The current head block number
        head: u64,
    },
}

#[cfg(test)]
mod tests {
    use alloy_rpc_types_eth::Filter;

    use super::*;

    #[test]
    fn test_log_range_from_and_to() {
        let from = 14000000u64;
        let to = 14000100u64;
        let info = ChainInfo { best_number: 15000000, ..Default::default() };
        let range = get_filter_block_range(Some(from), Some(to), info.best_number, info).unwrap();
        assert_eq!(range, (from, to));
    }

    #[test]
    fn test_log_range_from() {
        let from = 14000000u64;
        let info = ChainInfo { best_number: 15000000, ..Default::default() };
        let range = get_filter_block_range(Some(from), None, 0, info).unwrap();
        assert_eq!(range, (from, info.best_number));
    }

    #[test]
    fn test_log_range_to() {
        let to = 14000000u64;
        let start_block = 0u64;
        let info = ChainInfo { best_number: 15000000, ..Default::default() };
        let range = get_filter_block_range(None, Some(to), start_block, info).unwrap();
        assert_eq!(range, (start_block, to));
    }

    #[test]
    fn test_log_range_higher_error() {
        // Range extends beyond head -> should error instead of clamping
        let from = 15000001u64;
        let to = 15000002u64;
        let info = ChainInfo { best_number: 15000000, ..Default::default() };
        let err = get_filter_block_range(Some(from), Some(to), info.best_number, info).unwrap_err();
        assert_eq!(
            err,
            FilterBlockRangeError::BlockRangeExceedsHead { requested: to, head: info.best_number }
        );
    }

    #[test]
    fn test_log_range_to_below_start_error() {
        // to_block < start_block, default from -> invalid range
        let to = 14000000u64;
        let info = ChainInfo { best_number: 15000000, ..Default::default() };
        let err = get_filter_block_range(None, Some(to), info.best_number, info).unwrap_err();
        assert_eq!(err, FilterBlockRangeError::InvalidBlockRange);
    }

    #[test]
    fn test_log_range_empty() {
        let info = ChainInfo { best_number: 15000000, ..Default::default() };
        let range = get_filter_block_range(None, None, info.best_number, info).unwrap();

        // no range given -> head
        assert_eq!(range, (info.best_number, info.best_number));
    }

    #[test]
    fn test_invalid_block_range_error() {
        let from = 100;
        let to = 50;
        let info = ChainInfo { best_number: 150, ..Default::default() };
        let err = get_filter_block_range(Some(from), Some(to), 0, info).unwrap_err();
        assert_eq!(err, FilterBlockRangeError::InvalidBlockRange);
    }

    #[test]
    fn test_block_range_exceeds_head_error() {
        let from = 100;
        let to = 200;
        let info = ChainInfo { best_number: 150, ..Default::default() };
        let err = get_filter_block_range(Some(from), Some(to), 0, info).unwrap_err();
        assert_eq!(
            err,
            FilterBlockRangeError::BlockRangeExceedsHead { requested: to, head: info.best_number }
        );
    }

    #[test]
    fn parse_log_from_only() {
        let s = r#"{"fromBlock":"0xf47a42","address":["0x7de93682b9b5d80d45cd371f7a14f74d49b0914c","0x0f00392fcb466c0e4e4310d81b941e07b4d5a079","0xebf67ab8cff336d3f609127e8bbf8bd6dd93cd81"],"topics":["0x0559884fd3a460db3073b7fc896cc77986f16e378210ded43186175bf646fc5f"]}"#;
        let filter: Filter = serde_json::from_str(s).unwrap();

        assert_eq!(filter.get_from_block(), Some(16022082));
        assert!(filter.get_to_block().is_none());

        let best_number = 17229427;
        let info = ChainInfo { best_number, ..Default::default() };

        let (from_block, to_block) = filter.block_option.as_range();

        let start_block = info.best_number;

        let (from_block_number, to_block_number) = get_filter_block_range(
            from_block.and_then(alloy_rpc_types_eth::BlockNumberOrTag::as_number),
            to_block.and_then(alloy_rpc_types_eth::BlockNumberOrTag::as_number),
            start_block,
            info,
        )
        .unwrap();
        assert_eq!(from_block_number, 16022082);
        assert_eq!(to_block_number, best_number);
    }
}
