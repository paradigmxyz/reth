//! Bounded RPC input for `eth_simulateV1`.

use alloy_rpc_types_eth::simulate::{
    RawSimulatePayload, RawSimulatePayloadError, SimulatePayload, SimulatePayloadLimitExceeded,
};
use reth_rpc_eth_types::{simulate::EthSimulateError, EthApiError};
use serde::de::DeserializeOwned;

/// Maximum number of calls accepted in one `eth_simulateV1` request.
const MAX_SIMULATE_CALLS: usize = 4096;

/// Decodes an `eth_simulateV1` payload with at most `max_blocks` blocks and
/// [`MAX_SIMULATE_CALLS`] calls.
///
/// Too many blocks is [`EthSimulateError::TooManyBlocks`], any other error
/// [`EthApiError::InvalidParams`].
pub(crate) fn parse_simulate_payload<TxReq: DeserializeOwned>(
    payload: RawSimulatePayload<TxReq>,
    max_blocks: usize,
) -> Result<SimulatePayload<TxReq>, EthApiError> {
    payload.parse(max_blocks, MAX_SIMULATE_CALLS).map_err(|err| match err {
        RawSimulatePayloadError::LimitExceeded(SimulatePayloadLimitExceeded::Blocks) => {
            EthApiError::other(EthSimulateError::TooManyBlocks)
        }
        err => EthApiError::InvalidParams(err.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rpc_types_eth::TransactionRequest;
    use jsonrpsee_types::error::ErrorObjectOwned;

    fn payload_with_calls(counts: &[usize]) -> String {
        let blocks = counts
            .iter()
            .map(|&count| format!(r#"{{"calls":[{}]}}"#, vec!["{}"; count].join(",")))
            .collect::<Vec<_>>()
            .join(",");
        format!(r#"{{"blockStateCalls":[{blocks}]}}"#)
    }

    fn parse(
        input: &str,
        max_blocks: usize,
    ) -> Result<SimulatePayload<TransactionRequest>, EthApiError> {
        parse_simulate_payload(serde_json::from_str(input).unwrap(), max_blocks)
    }

    #[test]
    fn uses_configured_block_limit() {
        let input = payload_with_calls(&vec![0; 1025]);
        assert_eq!(parse(&input, 1025).unwrap().block_state_calls.len(), 1025);
        let err: ErrorObjectOwned = parse(&input, 1024).unwrap_err().into();
        assert_eq!(err.code(), -38026);
    }

    #[test]
    fn bounds_calls_across_blocks() {
        let input = payload_with_calls(&[MAX_SIMULATE_CALLS - 1, 2]);
        let err: ErrorObjectOwned = parse(&input, 2).unwrap_err().into();
        assert_eq!(err.code(), -32602);
    }

    #[test]
    fn accepts_call_limit() {
        let input = payload_with_calls(&[MAX_SIMULATE_CALLS]);
        assert_eq!(parse(&input, 1).unwrap().block_state_calls[0].calls.len(), MAX_SIMULATE_CALLS);
    }

    #[test]
    fn preserves_payload_fields() {
        let input = r#"{"blockStateCalls":[{"calls":[{}]}],"traceTransfers":true,"validation":true,"returnFullTransactions":true}"#;
        let expected = serde_json::from_str::<SimulatePayload<TransactionRequest>>(input).unwrap();
        let parsed = parse(input, 1).unwrap();
        assert_eq!(serde_json::to_value(parsed).unwrap(), serde_json::to_value(expected).unwrap());
    }
}
