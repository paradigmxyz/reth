//! Bounded RPC input for `eth_callMany`, `debug_traceCallMany` and `trace_callMany`.

use alloy_rpc_types_eth::{CallManyList, CallManySeed};
use reth_rpc_server_types::constants::DEFAULT_MAX_CALL_MANY_CALLS;
use serde::{
    de::{DeserializeSeed, Error as _},
    Deserialize, Deserializer, Serialize,
};

/// The calls of a `*_callMany` request, decoded with at most [`DEFAULT_MAX_CALL_MANY_CALLS`] calls.
///
/// Calls are decoded straight from the params, so input past the limit is rejected without being
/// decoded or retained.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct BoundedCallMany<T>(pub T);

impl<T> From<T> for BoundedCallMany<T> {
    fn from(calls: T) -> Self {
        Self(calls)
    }
}

impl<'de, T: CallManyList> Deserialize<'de> for BoundedCallMany<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        CallManySeed::new(DEFAULT_MAX_CALL_MANY_CALLS).deserialize(deserializer)?.map(Self).map_err(
            |_| D::Error::custom(format!("call count exceeds limit {DEFAULT_MAX_CALL_MANY_CALLS}")),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::map::HashSet;
    use alloy_rpc_types_eth::{Bundle, TransactionRequest};
    use jsonrpsee_types::{error::ErrorObjectOwned, Params};
    use serde::de::IgnoredAny;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Size of the request body a public RPC proxy accepts.
    const BODY_LIMIT: usize = 4 * 1024 * 1024;

    static DECODED: AtomicUsize = AtomicUsize::new(0);

    /// A transaction request that counts how often it is decoded.
    #[derive(Debug)]
    struct CountedRequest;

    impl<'de> Deserialize<'de> for CountedRequest {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            IgnoredAny::deserialize(deserializer)?;
            DECODED.fetch_add(1, Ordering::Relaxed);
            Ok(Self)
        }
    }

    fn bundles(counts: &[usize]) -> String {
        let bundles = counts
            .iter()
            .map(|&count| format!(r#"{{"transactions":[{}]}}"#, vec!["{}"; count].join(",")))
            .collect::<Vec<_>>()
            .join(",");
        format!("[{bundles}]")
    }

    fn trace_calls(call: &str, count: usize) -> String {
        format!("[{}]", vec![call; count].join(","))
    }

    /// Decodes `input` as the first positional param, like the RPC server does.
    fn parse<T: CallManyList>(input: &str) -> Result<T, ErrorObjectOwned> {
        let params = format!("[{input}]");
        Params::new(Some(&params)).sequence().next::<BoundedCallMany<T>>().map(|calls| calls.0)
    }

    fn assert_limit_err(err: ErrorObjectOwned) {
        assert_eq!(err.code(), -32602);
        assert_eq!(
            err.message(),
            format!("call count exceeds limit {DEFAULT_MAX_CALL_MANY_CALLS}")
        );
    }

    #[test]
    fn accepts_call_limit() {
        let input = bundles(&[DEFAULT_MAX_CALL_MANY_CALLS - 1, 1]);
        let parsed = parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap();
        assert_eq!(
            parsed.iter().map(|bundle| bundle.transactions.len()).sum::<usize>(),
            DEFAULT_MAX_CALL_MANY_CALLS
        );

        let input = trace_calls(r#"[{},["trace"]]"#, DEFAULT_MAX_CALL_MANY_CALLS);
        let parsed = parse::<Vec<(TransactionRequest, HashSet<String>)>>(&input).unwrap();
        assert_eq!(parsed.len(), DEFAULT_MAX_CALL_MANY_CALLS);
    }

    #[test]
    fn bounds_calls_across_bundles() {
        let input = bundles(&[DEFAULT_MAX_CALL_MANY_CALLS, 1]);
        assert_limit_err(parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err());
    }

    #[test]
    fn counts_empty_bundles() {
        let input = bundles(&vec![0; DEFAULT_MAX_CALL_MANY_CALLS + 1]);
        assert_limit_err(parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err());
    }

    /// A request body of empty objects decodes at most the limit before it is rejected, so it can't
    /// expand into a full transaction request per `{}`.
    #[test]
    fn bounds_empty_object_amplification() {
        let calls = BODY_LIMIT / 3;
        assert_limit_err(parse::<Vec<Bundle<CountedRequest>>>(&bundles(&[calls])).unwrap_err());

        let calls = BODY_LIMIT / 8;
        let input = trace_calls("[{},[]]", calls);
        assert_limit_err(parse::<Vec<(CountedRequest, HashSet<String>)>>(&input).unwrap_err());

        assert!(DECODED.load(Ordering::Relaxed) <= 2 * DEFAULT_MAX_CALL_MANY_CALLS);
    }

    #[test]
    fn counts_array_encoded_bundles() {
        let input = r#"[[[{}, {}], null], [[{}]]]"#;
        let parsed = parse::<Vec<Bundle<TransactionRequest>>>(input).unwrap();
        assert_eq!(parsed.iter().map(|bundle| bundle.transactions.len()).sum::<usize>(), 3);

        let input =
            format!("[[[{}], null]]", vec!["{}"; DEFAULT_MAX_CALL_MANY_CALLS + 1].join(","));
        assert_limit_err(parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err());
    }

    #[test]
    fn rejects_malformed_input() {
        let err = parse::<Vec<Bundle<TransactionRequest>>>(r#"{"transactions":[]}"#).unwrap_err();
        assert_eq!(err.code(), -32602);
        assert_eq!(
            err.message(),
            "invalid type: map, expected an array of bundles at line 1 column 0"
        );
    }
}
