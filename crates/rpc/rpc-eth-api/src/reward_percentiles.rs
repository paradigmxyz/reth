//! Bounded RPC input for `eth_feeHistory` reward percentiles.

use reth_rpc_eth_types::EthApiError;
use reth_rpc_server_types::constants::gas_oracle::MAX_REWARD_PERCENTILE_COUNT;
use serde::{
    de::{Error as _, IgnoredAny, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::fmt;

/// Reward percentiles decoded with at most [`MAX_REWARD_PERCENTILE_COUNT`] values.
///
/// This RPC decoding cap also applies when the gas oracle is configured to allow more values.
/// Typed internal callers remain subject to the gas oracle's configured limit.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct BoundedRewardPercentiles(pub Vec<f64>);

impl From<Vec<f64>> for BoundedRewardPercentiles {
    fn from(percentiles: Vec<f64>) -> Self {
        Self(percentiles)
    }
}

impl<'de> Deserialize<'de> for BoundedRewardPercentiles {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(RewardPercentilesVisitor)
    }
}

/// Collects at most the RPC limit and rejects the first excess element.
struct RewardPercentilesVisitor;

impl<'de> Visitor<'de> for RewardPercentilesVisitor {
    type Value = BoundedRewardPercentiles;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of reward percentiles")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut percentiles = Vec::new();
        for _ in 0..MAX_REWARD_PERCENTILE_COUNT {
            let Some(percentile) = seq.next_element()? else {
                return Ok(BoundedRewardPercentiles(percentiles))
            };
            percentiles.push(percentile);
        }

        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(A::Error::custom(EthApiError::InvalidRewardPercentiles))
        }
        Ok(BoundedRewardPercentiles(percentiles))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpsee_types::{error::INVALID_PARAMS_CODE, Params};
    use serde::de::value::{Error, SeqDeserializer};
    use std::cell::Cell;

    #[test]
    fn stops_at_first_excess_value() {
        let consumed = Cell::new(0);
        let values = (0..1000).map(|_| {
            consumed.set(consumed.get() + 1);
            0.0
        });
        let deserializer = SeqDeserializer::<_, Error>::new(values);
        let err = BoundedRewardPercentiles::deserialize(deserializer).unwrap_err();
        assert_eq!(err.to_string(), "invalid reward percentiles");
        assert_eq!(consumed.get(), MAX_REWARD_PERCENTILE_COUNT as usize + 1);
    }

    #[test]
    fn preserves_values_and_serialization() {
        let values = vec![0.0, 50.5, 100.0];
        let input = serde_json::to_string(&values).unwrap();
        let parsed = serde_json::from_str::<BoundedRewardPercentiles>(&input).unwrap();
        assert_eq!(parsed.0, values);
        assert_eq!(serde_json::to_string(&parsed).unwrap(), input);
        assert_eq!(BoundedRewardPercentiles::from(values.clone()).0, values);
    }

    #[test]
    fn bounds_length() {
        for count in [0, 1, MAX_REWARD_PERCENTILE_COUNT - 1, MAX_REWARD_PERCENTILE_COUNT] {
            let values = vec![0.0; count as usize];
            let input = serde_json::to_string(&values).unwrap();
            assert_eq!(serde_json::from_str::<BoundedRewardPercentiles>(&input).unwrap().0, values);
        }
        let input =
            serde_json::to_string(&vec![0.0; MAX_REWARD_PERCENTILE_COUNT as usize + 1]).unwrap();
        let err = serde_json::from_str::<BoundedRewardPercentiles>(&input).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("invalid reward percentiles at line 1 column {}", input.len())
        );
    }

    #[test]
    fn rejects_non_numeric_excess_value() {
        let input = format!(
            "[{}null,{{\"nested\":[true,false]}}]",
            "0,".repeat(MAX_REWARD_PERCENTILE_COUNT as usize)
        );
        let err = serde_json::from_str::<BoundedRewardPercentiles>(&input).unwrap_err();
        assert_eq!(err.to_string(), "invalid reward percentiles at line 1 column 206");
    }

    #[test]
    fn rejects_malformed_percentiles() {
        for input in ["{}", "42", r#""text""#, "[null]", r#"["1"]"#, "[[0]]", "[1e400]"] {
            let params = format!("[{input}]");
            let err = Params::new(Some(&params)).one::<BoundedRewardPercentiles>().unwrap_err();
            assert_eq!(err.code(), INVALID_PARAMS_CODE);
        }
    }

    #[test]
    fn preserves_optional_rpc_parameter() {
        for input in [r#"["0x1","latest"]"#, r#"["0x1","latest",null]"#] {
            let params = Params::new(Some(input));
            let mut seq = params.sequence();
            seq.next::<&str>().unwrap();
            seq.next::<&str>().unwrap();
            assert!(seq.optional_next::<BoundedRewardPercentiles>().unwrap().is_none());
        }
        let params = Params::new(Some(r#"["0x1","latest",[]]"#));
        let mut seq = params.sequence();
        seq.next::<&str>().unwrap();
        seq.next::<&str>().unwrap();
        assert!(seq.optional_next::<BoundedRewardPercentiles>().unwrap().unwrap().0.is_empty());
    }
}
