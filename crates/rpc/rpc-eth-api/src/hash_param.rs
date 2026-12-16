//! RPC input for 32-byte hashes.

use alloy_primitives::B256;
use serde::{
    de::{Error, Visitor},
    Deserialize, Deserializer,
};
use std::fmt;

/// A 32-byte hash parameter that must be a `0x`-prefixed hex string.
///
/// [`B256`] also deserializes from unprefixed hex and byte arrays, which genesis and config files
/// rely on but the `hash32` schema of the execution APIs forbids.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefixedB256(pub B256);

impl From<B256> for PrefixedB256 {
    fn from(hash: B256) -> Self {
        Self(hash)
    }
}

impl<'de> Deserialize<'de> for PrefixedB256 {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(PrefixedB256Visitor)
    }
}

/// Rejects strings without the prefix before decoding them.
struct PrefixedB256Visitor;

impl Visitor<'_> for PrefixedB256Visitor {
    type Value = PrefixedB256;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a 0x-prefixed 32-byte hex string")
    }

    fn visit_str<E: Error>(self, value: &str) -> Result<Self::Value, E> {
        if !value.starts_with("0x") {
            return Err(E::custom("hex string without 0x prefix"))
        }
        value.parse().map(PrefixedB256).map_err(E::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::b256;
    use serde_json::json;

    const HASH: B256 = b256!("0xabcdef0000000000000000000000000000000000000000000000000000000001");

    #[test]
    fn accepts_prefixed_hashes() {
        let lower = format!("{HASH:#x}");
        let upper = format!("0x{}", lower[2..].to_uppercase());
        for value in [lower, upper] {
            let hash = serde_json::from_value::<PrefixedB256>(json!(value)).unwrap();
            assert_eq!(hash, PrefixedB256(HASH));
        }
    }

    #[test]
    fn rejects_other_encodings() {
        let digits = format!("{HASH:x}");
        for (value, expected) in [
            (json!(digits), "hex string without 0x prefix"),
            (json!(format!("0X{digits}")), "hex string without 0x prefix"),
            (json!(""), "hex string without 0x prefix"),
            (json!("0x"), "invalid string length"),
            (json!(format!("0x0x{digits}")), "invalid string length"),
            (json!(format!("0x{}", &digits[2..])), "invalid string length"),
            (json!(1), "invalid type: integer `1`, expected a 0x-prefixed 32-byte hex string"),
            (json!(HASH.0), "invalid type: sequence, expected a 0x-prefixed 32-byte hex string"),
            (json!(null), "invalid type: null, expected a 0x-prefixed 32-byte hex string"),
        ] {
            let err = serde_json::from_value::<PrefixedB256>(value.clone()).unwrap_err();
            assert_eq!(err.to_string(), expected, "{value}");
        }
    }
}
