//! Bounded decoding of reward percentiles for `eth_feeHistory`.

use reth_rpc_eth_types::EthApiError;
use serde::{
    de::{Error as _, IgnoredAny, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::value::RawValue;
use std::fmt;

/// Reward percentiles decoded only after the configured count limit is known.
///
/// RPC input borrows the raw JSON to avoid allocating an unbounded `Vec<f64>` before the
/// handler can apply the gas oracle's limit. Serialization uses the ordinary array encoding.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum RewardPercentiles<'a> {
    /// Borrowed RPC input, retained until the handler applies its configured limit.
    Raw(&'a RawValue),
    /// Typed percentiles supplied by an internal caller.
    Parsed(Vec<f64>),
}

impl From<Vec<f64>> for RewardPercentiles<'_> {
    fn from(percentiles: Vec<f64>) -> Self {
        Self::Parsed(percentiles)
    }
}

impl<'de> Deserialize<'de> for RewardPercentiles<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        <&RawValue>::deserialize(deserializer).map(Self::Raw)
    }
}

impl RewardPercentiles<'_> {
    /// Returns the percentiles if their count is at most `max`.
    ///
    /// Malformed arrays and excessive counts return [`EthApiError::InvalidRewardPercentiles`].
    /// The first excess value is skipped without allocating or decoding it as a number.
    pub fn into_inner(self, max: u64) -> Result<Vec<f64>, EthApiError> {
        match self {
            Self::Raw(raw) => {
                let mut deserializer = serde_json::Deserializer::from_str(raw.get());
                deserializer
                    .deserialize_seq(RewardPercentilesVisitor { max })
                    .map_err(|_| EthApiError::InvalidRewardPercentiles)
            }
            Self::Parsed(percentiles) => {
                if percentiles.len() as u64 > max {
                    return Err(EthApiError::InvalidRewardPercentiles)
                }
                Ok(percentiles)
            }
        }
    }
}

/// Collects at most the configured number of percentiles, ignoring any excess values.
struct RewardPercentilesVisitor {
    max: u64,
}

impl<'de> Visitor<'de> for RewardPercentilesVisitor {
    type Value = Vec<f64>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of reward percentiles")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut percentiles = Vec::new();
        while (percentiles.len() as u64) < self.max {
            let Some(percentile) = seq.next_element::<f64>()? else { return Ok(percentiles) };
            percentiles.push(percentile);
        }

        // RawValue has already validated the entire array, so stop at the first excess value.
        if seq.next_element::<IgnoredAny>()?.is_some() {
            return Err(A::Error::custom(EthApiError::InvalidRewardPercentiles))
        }
        Ok(percentiles)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpsee_types::{
        error::{ErrorObjectOwned, INVALID_PARAMS_CODE},
        Params,
    };
    use reth_rpc_server_types::constants::gas_oracle::MAX_REWARD_PERCENTILE_COUNT;
    use serde::de::value::{Error, SeqDeserializer};
    use std::cell::Cell;

    #[test]
    fn borrows_rpc_input_and_preserves_serialization() {
        let input = "[0, 50.5, 100]";
        let parsed = serde_json::from_str::<RewardPercentiles<'_>>(input).unwrap();
        let RewardPercentiles::Raw(raw) = &parsed else { panic!("input must be borrowed") };
        assert_eq!(raw.get().as_ptr(), input.as_ptr());
        assert_eq!(serde_json::to_string(&parsed).unwrap(), input);
        assert_eq!(parsed.into_inner(3).unwrap(), vec![0.0, 50.5, 100.0]);
        let typed = RewardPercentiles::from(vec![0.0, 50.5, 100.0]);
        assert_eq!(serde_json::to_string(&typed).unwrap(), "[0.0,50.5,100.0]");
        assert_eq!(typed.into_inner(3).unwrap(), vec![0.0, 50.5, 100.0]);
    }

    #[test]
    fn honors_configured_limits_including_above_default() {
        for max in [0, 1, MAX_REWARD_PERCENTILE_COUNT, MAX_REWARD_PERCENTILE_COUNT + 1] {
            let values = vec![0.0; max as usize];
            let input = serde_json::to_string(&values).unwrap();
            let parsed = serde_json::from_str::<RewardPercentiles<'_>>(&input).unwrap();
            assert_eq!(parsed.into_inner(max).unwrap(), values);
            assert_eq!(RewardPercentiles::from(values).into_inner(max).unwrap().len() as u64, max);

            let input = serde_json::to_string(&vec![0.0; max as usize + 1]).unwrap();
            let parsed = serde_json::from_str::<RewardPercentiles<'_>>(&input).unwrap();
            let err: ErrorObjectOwned = parsed.into_inner(max).unwrap_err().into();
            assert_eq!(err.code(), INVALID_PARAMS_CODE);
            assert_eq!(err.message(), "invalid reward percentiles");
            assert!(matches!(
                RewardPercentiles::from(vec![0.0; max as usize + 1]).into_inner(max),
                Err(EthApiError::InvalidRewardPercentiles)
            ));
        }
    }

    #[test]
    fn rejects_malformed_percentiles() {
        for input in ["{}", "42", r#""text""#, "[null]", r#"["1"]"#, "[[0]]", "[1e400]"] {
            let parsed = serde_json::from_str::<RewardPercentiles<'_>>(input).unwrap();
            assert!(matches!(
                parsed.into_inner(MAX_REWARD_PERCENTILE_COUNT),
                Err(EthApiError::InvalidRewardPercentiles)
            ));
        }
    }

    #[test]
    fn preserves_optional_rpc_parameter() {
        for input in [r#"["0x1","latest"]"#, r#"["0x1","latest",null]"#] {
            let params = Params::new(Some(input));
            let mut seq = params.sequence();
            seq.next::<&str>().unwrap();
            seq.next::<&str>().unwrap();
            assert!(seq.optional_next::<RewardPercentiles<'_>>().unwrap().is_none());
        }
        let params = Params::new(Some(r#"["0x1","latest",[]]"#));
        let mut seq = params.sequence();
        seq.next::<&str>().unwrap();
        seq.next::<&str>().unwrap();
        let parsed = seq.optional_next::<RewardPercentiles<'_>>().unwrap().unwrap();
        assert_eq!(parsed.into_inner(0).unwrap(), Vec::<f64>::new());
    }

    #[test]
    fn rejects_large_rpc_array_without_collecting_it() {
        let input = format!(r#"["0x1","latest",[{}0]]"#, "0,".repeat(1024 * 1024));
        let params = Params::new(Some(&input));
        let mut seq = params.sequence();
        seq.next::<&str>().unwrap();
        seq.next::<&str>().unwrap();
        let parsed = seq.optional_next::<RewardPercentiles<'_>>().unwrap().unwrap();
        assert!(matches!(
            parsed.into_inner(MAX_REWARD_PERCENTILE_COUNT),
            Err(EthApiError::InvalidRewardPercentiles)
        ));
    }

    #[test]
    fn stops_decoding_at_the_configured_limit() {
        let consumed = Cell::new(0);
        let values =
            std::iter::repeat_n(0.0, 1_000_000).inspect(|_| consumed.set(consumed.get() + 1));
        let err = SeqDeserializer::<_, Error>::new(values)
            .deserialize_seq(RewardPercentilesVisitor { max: MAX_REWARD_PERCENTILE_COUNT })
            .unwrap_err();
        assert_eq!(err.to_string(), "invalid reward percentiles");
        assert_eq!(consumed.get(), MAX_REWARD_PERCENTILE_COUNT + 1);
    }

    #[test]
    fn rejects_invalid_json_after_the_count_limit() {
        for tail in ["invalid]", "0] false"] {
            let input = format!("[{}{tail}", "0,".repeat(MAX_REWARD_PERCENTILE_COUNT as usize));
            let err = serde_json::from_str::<RewardPercentiles<'_>>(&input).unwrap_err();
            assert_eq!(err.classify(), serde_json::error::Category::Syntax);
        }
    }
}
