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
        deserializer.deserialize_seq(RewardPercentilesVisitor)?.map_err(D::Error::custom)
    }
}

/// Collects at most the RPC limit and skips excess elements without decoding them as numbers.
struct RewardPercentilesVisitor;

impl<'de> Visitor<'de> for RewardPercentilesVisitor {
    type Value = Result<BoundedRewardPercentiles, EthApiError>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of reward percentiles")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut percentiles = Vec::new();
        for _ in 0..MAX_REWARD_PERCENTILE_COUNT {
            let Some(percentile) = seq.next_element()? else {
                return Ok(Ok(BoundedRewardPercentiles(percentiles)))
            };
            percentiles.push(percentile);
        }

        let mut exceeded = false;
        while seq.next_element::<IgnoredAny>()?.is_some() {
            exceeded = true;
        }
        Ok(if exceeded {
            Err(EthApiError::InvalidRewardPercentiles)
        } else {
            Ok(BoundedRewardPercentiles(percentiles))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpsee_types::{error::INVALID_PARAMS_CODE, Params};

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
        assert_eq!(err.to_string(), "invalid reward percentiles");
    }

    #[test]
    fn skips_excess_values_without_decoding_them() {
        let input = format!(
            "[{}null,{{\"nested\":[true,false]}}]",
            "0,".repeat(MAX_REWARD_PERCENTILE_COUNT as usize)
        );
        let err = serde_json::from_str::<BoundedRewardPercentiles>(&input).unwrap_err();
        assert_eq!(err.to_string(), "invalid reward percentiles");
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

    #[test]
    fn rejects_invalid_json_after_the_count_limit() {
        for tail in ["invalid]", "0,]"] {
            let input = format!("[{}{tail}", "0,".repeat(MAX_REWARD_PERCENTILE_COUNT as usize));
            let err = serde_json::from_str::<BoundedRewardPercentiles>(&input).unwrap_err();
            assert_eq!(err.classify(), serde_json::error::Category::Syntax);
        }
    }
}
