//! Bounded RPC input for `eth_callMany`, `debug_traceCallMany` and `trace_callMany`.

use alloy_rpc_types_eth::{CallManyList, RawCallMany, RawCallManyError};
use reth_rpc_eth_types::EthApiError;
use reth_rpc_server_types::constants::DEFAULT_MAX_CALL_MANY_CALLS;

/// Maximum length of a decode error message, which can quote request input. Matches the cap
/// jsonrpsee applies to the params errors it reports itself.
const MAX_INVALID_PARAMS_LEN: usize = 1024;

/// Decodes the calls of a `*_callMany` request, allowing at most [`DEFAULT_MAX_CALL_MANY_CALLS`].
///
/// Returns [`EthApiError::InvalidParams`] if the input is malformed or has too many calls.
pub fn parse_call_many<T: CallManyList>(calls: RawCallMany<T>) -> Result<T, EthApiError> {
    calls.parse(DEFAULT_MAX_CALL_MANY_CALLS).map_err(|err| {
        let mut msg = match err {
            RawCallManyError::LimitExceeded(_) => {
                format!("call count exceeds limit {DEFAULT_MAX_CALL_MANY_CALLS}")
            }
            err => err.to_string(),
        };
        msg.truncate(msg.floor_char_boundary(MAX_INVALID_PARAMS_LEN));
        EthApiError::InvalidParams(msg)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::map::HashSet;
    use alloy_rpc_types_eth::{Bundle, TransactionRequest};
    use jsonrpsee_types::error::ErrorObjectOwned;
    use serde::{de::IgnoredAny, Deserialize, Deserializer};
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

    fn parse<T: CallManyList>(input: &str) -> Result<T, EthApiError> {
        parse_call_many(serde_json::from_str::<RawCallMany<T>>(input).unwrap())
    }

    fn limit_err() -> String {
        format!("call count exceeds limit {DEFAULT_MAX_CALL_MANY_CALLS}")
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
        let err = parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err();
        assert_eq!(err.to_string(), limit_err());
        let err: ErrorObjectOwned = err.into();
        assert_eq!(err.code(), -32602);
    }

    #[test]
    fn counts_empty_bundles() {
        let input = bundles(&vec![0; DEFAULT_MAX_CALL_MANY_CALLS + 1]);
        let err = parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err();
        assert_eq!(err.to_string(), limit_err());
    }

    /// A request body of empty objects decodes at most the limit before it is rejected, so it can't
    /// expand into a full transaction request per `{}`.
    #[test]
    fn bounds_empty_object_amplification() {
        let calls = BODY_LIMIT / 3;
        let err = parse::<Vec<Bundle<CountedRequest>>>(&bundles(&[calls])).unwrap_err();
        assert_eq!(err.to_string(), limit_err());

        let calls = BODY_LIMIT / 8;
        let input = trace_calls("[{},[]]", calls);
        let err = parse::<Vec<(CountedRequest, HashSet<String>)>>(&input).unwrap_err();
        assert_eq!(err.to_string(), limit_err());

        assert!(DECODED.load(Ordering::Relaxed) <= 2 * DEFAULT_MAX_CALL_MANY_CALLS);
    }

    #[test]
    fn counts_array_encoded_bundles() {
        let input = r#"[[[{}, {}], null], [[{}]]]"#;
        let parsed = parse::<Vec<Bundle<TransactionRequest>>>(input).unwrap();
        assert_eq!(parsed.iter().map(|bundle| bundle.transactions.len()).sum::<usize>(), 3);

        let input =
            format!("[[[{}], null]]", vec!["{}"; DEFAULT_MAX_CALL_MANY_CALLS + 1].join(","));
        let err = parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err();
        assert_eq!(err.to_string(), limit_err());
    }

    #[test]
    fn rejects_malformed_input() {
        let err = parse::<Vec<Bundle<TransactionRequest>>>(r#"{"transactions":[]}"#).unwrap_err();
        let err: ErrorObjectOwned = err.into();
        assert_eq!(err.code(), -32602);
    }

    #[test]
    fn truncates_decode_errors() {
        let input = format!(r#""{}""#, "a".repeat(4 * MAX_INVALID_PARAMS_LEN));
        let err = parse::<Vec<Bundle<TransactionRequest>>>(&input).unwrap_err();
        assert_eq!(err.to_string().len(), MAX_INVALID_PARAMS_LEN);
    }
}
