use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{map::HashSet, Address, BlockHash, Bytes, B256};
use alloy_rpc_types_eth::{state::StateOverride, BlockOverrides};
use alloy_rpc_types_trace::{
    filter::{TraceFilter, TraceFilterMode},
    opcode::{BlockOpcodeGas, TransactionOpcodeGas},
    parity::*,
};
use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use reth_rpc_eth_api::CallManyRequest;
use serde::{
    de::{self, IntoDeserializer},
    Deserialize, Deserializer, Serialize, Serializer,
};

/// Ethereum trace API
#[rpc(server, namespace = "trace")]
pub trait TraceApi<TxReq> {
    /// Executes the given call and returns a number of possible traces for it.
    #[method(name = "call")]
    async fn trace_call(
        &self,
        call: TxReq,
        trace_types: HashSet<TraceType>,
        block_id: Option<BlockId>,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> RpcResult<TraceResults>;

    /// Performs multiple call traces on top of the same block, defaulting to latest when no block
    /// is specified. Each call is executed with the preceding calls applied first, allowing
    /// dependent transactions to be traced.
    ///
    /// State and block overrides apply once, before the first call, and the block override holds
    /// for every call.
    #[method(name = "callMany")]
    async fn trace_call_many(
        &self,
        calls: CallManyRequest<Vec<(TxReq, HashSet<TraceType>)>>,
        block_id: Option<BlockId>,
        state_overrides: Option<StateOverride>,
        block_overrides: Option<Box<BlockOverrides>>,
    ) -> RpcResult<Vec<TraceResults>>;

    /// Traces a call to `eth_sendRawTransaction` without making the call, returning the traces.
    ///
    /// Expects a raw transaction data
    #[method(name = "rawTransaction")]
    async fn trace_raw_transaction(
        &self,
        data: Bytes,
        trace_types: HashSet<TraceType>,
        block_id: Option<BlockId>,
    ) -> RpcResult<TraceResults>;

    /// Replays all transactions in a block returning the requested traces for each transaction.
    #[method(name = "replayBlockTransactions")]
    async fn replay_block_transactions(
        &self,
        block_id: BlockId,
        trace_types: HashSet<TraceType>,
    ) -> RpcResult<Option<Vec<TraceResultsWithTransactionHash>>>;

    /// Replays a transaction, returning the traces or `None` if the transaction does not exist.
    #[method(name = "replayTransaction")]
    async fn replay_transaction(
        &self,
        transaction: B256,
        trace_types: HashSet<TraceType>,
    ) -> RpcResult<Option<TraceResultsWithTransactionHash>>;

    /// Returns traces created at given block.
    #[method(name = "block")]
    async fn trace_block(
        &self,
        block_id: BlockId,
    ) -> RpcResult<Option<Vec<LocalizedTransactionTrace>>>;

    /// Returns traces matching given filter.
    ///
    /// This is similar to `eth_getLogs` but for traces. Omitted range bounds default to latest,
    /// and a bound may also be one of the `earliest`, `latest`, `safe` and `finalized` tags.
    #[method(name = "filter")]
    async fn trace_filter(
        &self,
        filter: TraceFilterRequest,
    ) -> RpcResult<Vec<LocalizedTransactionTrace>>;

    /// Returns the transaction trace at the given `traceAddress` path.
    ///
    /// An empty path selects the root, `["0x0"]` selects its first child, and `["0x0", "0x1"]`
    /// selects that child's second child. Path entries are hex quantities. Returns `None` if the
    /// transaction or path does not exist.
    /// Callers requiring a flat index can index the result of `trace_transaction` instead.
    #[method(name = "get")]
    async fn trace_get(
        &self,
        hash: B256,
        indices: Vec<TraceAddressIndex>,
    ) -> RpcResult<Option<LocalizedTransactionTrace>>;

    /// Returns all traces of given transaction.
    #[method(name = "transaction")]
    async fn trace_transaction(
        &self,
        hash: B256,
    ) -> RpcResult<Option<Vec<LocalizedTransactionTrace>>>;

    /// Returns all opcodes with their count and combined gas usage for the given transaction in no
    /// particular order.
    #[method(name = "transactionOpcodeGas")]
    async fn trace_transaction_opcode_gas(
        &self,
        tx_hash: B256,
    ) -> RpcResult<Option<TransactionOpcodeGas>>;

    /// Returns the opcodes of all transactions in the given block.
    ///
    /// This is the same as `trace_transactionOpcodeGas` but for all transactions in a block.
    #[method(name = "blockOpcodeGas")]
    async fn trace_block_opcode_gas(&self, block_id: BlockId) -> RpcResult<Option<BlockOpcodeGas>>;
}

/// An index into a `traceAddress` path, encoded as a hex quantity such as `"0x1"`.
///
/// Unlike [`alloy_rpc_types_eth::Index`], JSON numbers, decimal strings and hex strings with
/// leading zeros or uppercase digits are rejected, so `traceAddress` entries taken from a trace
/// must be converted to hex quantities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TraceAddressIndex(pub usize);

impl From<TraceAddressIndex> for usize {
    fn from(index: TraceAddressIndex) -> Self {
        index.0
    }
}

impl Serialize for TraceAddressIndex {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("{:#x}", self.0))
    }
}

impl<'de> Deserialize<'de> for TraceAddressIndex {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = String::deserialize(deserializer)?;
        let digits = value
            .strip_prefix("0x")
            .filter(|digits| {
                matches!(digits.as_bytes(), [b'0'] | [b'1'..=b'9' | b'a'..=b'f', ..]) &&
                    digits.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
            .ok_or_else(|| {
                de::Error::invalid_value(de::Unexpected::Str(&value), &"a hex quantity")
            })?;
        usize::from_str_radix(digits, 16).map(Self).map_err(de::Error::custom)
    }
}

/// The parameter of `trace_filter`: a [`TraceFilter`] whose `fromBlock` and `toBlock` may also be
/// a block tag.
///
/// [`TraceFilter`] types its bounds as block numbers, so a bound given as one of the tags
/// `earliest`, `latest`, `safe`, `finalized` or `pending` is taken out before the rest is parsed as
/// a [`TraceFilter`], and its `from_block` or `to_block` is then `None`. Numeric bounds are parsed
/// by [`TraceFilter`] as before. The server resolves the tags; it rejects `pending`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TraceFilterRequest {
    /// The filter, without the bounds given as tags.
    pub filter: TraceFilter,
    /// The `fromBlock` bound, when given as a tag.
    pub from_tag: Option<BlockNumberOrTag>,
    /// The `toBlock` bound, when given as a tag.
    pub to_tag: Option<BlockNumberOrTag>,
}

impl From<TraceFilter> for TraceFilterRequest {
    fn from(filter: TraceFilter) -> Self {
        Self { filter, from_tag: None, to_tag: None }
    }
}

impl<'de> Deserialize<'de> for TraceFilterRequest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let TaggedTraceFilter {
            from_block,
            to_block,
            from_address,
            to_address,
            mode,
            after,
            count,
            block_hash,
        } = TaggedTraceFilter::deserialize(deserializer)?;
        let (from_block, from_tag) = from_block.map(Bound::split).unwrap_or_default();
        let (to_block, to_tag) = to_block.map(Bound::split).unwrap_or_default();
        Ok(Self {
            filter: TraceFilter {
                from_block,
                to_block,
                from_address,
                to_address,
                mode,
                after,
                count,
                block_hash,
            },
            from_tag,
            to_tag,
        })
    }
}

/// [`TraceFilter`] with bounds that may also be tags; derived serde rejects unknown and repeated
/// members as [`TraceFilter`] does.
#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct TaggedTraceFilter {
    #[serde(default)]
    from_block: Option<Bound>,
    #[serde(default)]
    to_block: Option<Bound>,
    #[serde(default, deserialize_with = "alloy_serde::null_as_default")]
    from_address: Vec<Address>,
    #[serde(default, deserialize_with = "alloy_serde::null_as_default")]
    to_address: Vec<Address>,
    #[serde(default, deserialize_with = "alloy_serde::null_as_default")]
    mode: TraceFilterMode,
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    count: Option<u64>,
    #[serde(default)]
    block_hash: Option<BlockHash>,
}

/// A `trace_filter` bound: a block number, parsed as [`TraceFilter`] parses it, or a tag.
enum Bound {
    Number(u64),
    Tag(BlockNumberOrTag),
}

impl Bound {
    const fn split(self) -> (Option<u64>, Option<BlockNumberOrTag>) {
        match self {
            Self::Number(number) => (Some(number), None),
            Self::Tag(tag) => (None, Some(tag)),
        }
    }
}

impl<'de> Deserialize<'de> for Bound {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoundVisitor;

        impl<'de> de::Visitor<'de> for BoundVisitor {
            type Value = Bound;

            fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str("a block number or tag")
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> Result<Bound, E> {
                alloy_serde::quantity::deserialize(value.into_deserializer()).map(Bound::Number)
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Bound, E> {
                Ok(match value {
                    "earliest" => Bound::Tag(BlockNumberOrTag::Earliest),
                    "latest" => Bound::Tag(BlockNumberOrTag::Latest),
                    "safe" => Bound::Tag(BlockNumberOrTag::Safe),
                    "finalized" => Bound::Tag(BlockNumberOrTag::Finalized),
                    "pending" => Bound::Tag(BlockNumberOrTag::Pending),
                    _ => Bound::Number(alloy_serde::quantity::deserialize(
                        value.into_deserializer(),
                    )?),
                })
            }
        }

        deserializer.deserialize_any(BoundVisitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn trace_address_index_accepts_hex_quantities() {
        for (value, expected) in [("0x0", 0), ("0x6", 6), ("0xa0", 160)] {
            let index = serde_json::from_value::<TraceAddressIndex>(json!(value)).unwrap();
            assert_eq!(index, TraceAddressIndex(expected));
            assert_eq!(serde_json::to_value(index).unwrap(), json!(value));
        }
        let max = format!("{:#x}", usize::MAX);
        let index = serde_json::from_value::<TraceAddressIndex>(json!(max)).unwrap();
        assert_eq!(index, TraceAddressIndex(usize::MAX));
        assert_eq!(serde_json::to_value(index).unwrap(), json!(max));
    }

    #[test]
    fn trace_address_index_rejects_other_encodings() {
        assert_eq!(
            serde_json::from_value::<TraceAddressIndex>(json!(6)).unwrap_err().to_string(),
            "invalid type: integer `6`, expected a string"
        );
        for value in ["6", "0x", "0x00", "0x06", "0xA", "0x1A", "0x+1"] {
            assert_eq!(
                serde_json::from_value::<TraceAddressIndex>(json!(value)).unwrap_err().to_string(),
                format!("invalid value: string {value:?}, expected a hex quantity")
            );
        }
        let overflow = format!("{:#x}0", usize::MAX);
        assert_eq!(
            serde_json::from_value::<TraceAddressIndex>(json!(overflow)).unwrap_err().to_string(),
            "number too large to fit in target type"
        );
    }

    #[test]
    fn trace_filter_request_rejects_duplicate_members() {
        for json in [
            r#"{"blockHash":"0x0000000000000000000000000000000000000000000000000000000000000001","blockHash":null,"fromBlock":"latest"}"#,
            r#"{"fromBlock":"latest","fromBlock":"0x1"}"#,
            r#"{"toBlock":"0x1","toBlock":"0x2"}"#,
        ] {
            let err = serde_json::from_str::<TraceFilterRequest>(json).unwrap_err();
            assert!(err.to_string().starts_with("duplicate field"), "{json}: {err}");
        }
        let request =
            serde_json::from_str::<TraceFilterRequest>(r#"{"fromBlock":"safe","toBlock":"0x2"}"#)
                .unwrap();
        assert_eq!(request.from_tag, Some(BlockNumberOrTag::Safe));
        assert_eq!(request.filter.to_block, Some(2));
    }

    #[test]
    fn trace_filter_request_rejects_raw_value_marker() {
        let json =
            r#"{"blockHash":{"$serde_json::private::RawValue":"null"},"fromBlock":"latest"}"#;
        assert!(serde_json::from_str::<TraceFilterRequest>(json).is_err());
    }

    #[test]
    fn trace_filter_request_member_names() {
        let request =
            serde_json::from_str::<TraceFilterRequest>(r#"{"fromBlock":"latest"}"#).unwrap();
        assert_eq!(request.from_tag, Some(BlockNumberOrTag::Latest));
        let err = serde_json::from_str::<TraceFilterRequest>(r#"{"unknown":0}"#).unwrap_err();
        assert!(err.to_string().starts_with("unknown field `unknown`"), "{err}");
    }

    #[test]
    fn trace_filter_request_matches_trace_filter_without_tags() {
        for filter in [
            json!({}),
            json!({ "fromBlock": "0x1", "toBlock": "0x2", "after": 1, "count": 2 }),
            json!({ "fromBlock": 1, "toBlock": null, "mode": "union" }),
            json!({ "fromAddress": null, "toAddress": [], "mode": null }),
            json!({ "blockHash": B256::with_last_byte(1) }),
            json!({ "fromBlock": "1" }),
            json!({ "fromBlock": "0x" }),
            json!({ "fromBlock": -1 }),
            json!({ "toBlock": "0x10000000000000000" }),
            json!({ "toBlock": "LATEST" }),
        ] {
            let expected = serde_json::from_value::<TraceFilter>(filter.clone());
            let actual = serde_json::from_value::<TraceFilterRequest>(filter.clone());
            match (expected, actual) {
                (Ok(expected), Ok(actual)) => assert_eq!(actual, expected.into(), "{filter}"),
                (Err(_), Err(_)) => {}
                (expected, actual) => panic!("{filter}: {expected:?} vs {actual:?}"),
            }
        }
    }
}
