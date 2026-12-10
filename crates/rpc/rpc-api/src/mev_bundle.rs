//! Bounded RPC input for `mev_simBundle`.

use alloy_rpc_types_mev::MevSendBundle;
use reth_rpc_server_types::constants::{MAX_BUNDLE_BODY_SIZE, MAX_NESTED_BUNDLE_DEPTH};
use serde::{
    de::{DeserializeSeed, Error as _, IgnoredAny, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use serde_json::value::RawValue;
use std::fmt;

/// A `mev_simBundle` bundle whose bodies hold at most [`MAX_BUNDLE_BODY_SIZE`] items and nest at
/// most [`MAX_NESTED_BUNDLE_DEPTH`] levels deep.
///
/// The limits are checked on the raw JSON before decoding, so an oversized body is rejected
/// without any of its items being decoded.
#[derive(Clone, Debug, Serialize)]
#[serde(transparent)]
pub struct BoundedMevSendBundle(pub MevSendBundle);

impl From<MevSendBundle> for BoundedMevSendBundle {
    fn from(bundle: MevSendBundle) -> Self {
        Self(bundle)
    }
}

impl<'de> Deserialize<'de> for BoundedMevSendBundle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        BundleShape { depth: 1 }
            .deserialize(&mut serde_json::Deserializer::from_str(raw.get()))
            .and_then(|()| serde_json::from_str(raw.get()))
            .map(Self)
            .map_err(D::Error::custom)
    }
}

// Checks a bundle at `depth`, in object or array form, without decoding it.
struct BundleShape {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for BundleShape {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BundleShape {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a bundle")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.check_depth()?;
        while let Some(key) = map.next_key()? {
            match key {
                ShapeKey::Body => map.next_value_seed(BodyShape { depth: self.depth })?,
                _ => map.next_value::<IgnoredAny>().map(drop)?,
            }
        }
        Ok(())
    }

    // Array-encoded bundles hold the body after the version and the inclusion.
    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.check_depth()?;
        for _ in 0..2 {
            if seq.next_element::<IgnoredAny>()?.is_none() {
                return Ok(())
            }
        }
        seq.next_element_seed(BodyShape { depth: self.depth })?;
        while seq.next_element::<IgnoredAny>()?.is_some() {}
        Ok(())
    }
}

impl BundleShape {
    // Rejects a bundle nested past the limit, matching the depth the handler checks.
    fn check_depth<E: serde::de::Error>(&self) -> Result<(), E> {
        if self.depth > MAX_NESTED_BUNDLE_DEPTH {
            return Err(E::custom(format!("bundle depth exceeds limit {MAX_NESTED_BUNDLE_DEPTH}")))
        }
        Ok(())
    }
}

// Counts the items of a bundle body at `depth` and checks their nested bundles.
struct BodyShape {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for BodyShape {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for BodyShape {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a bundle body")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        let mut items = 0;
        while seq.next_element_seed(ItemShape { depth: self.depth })?.is_some() {
            items += 1;
            if items > MAX_BUNDLE_BODY_SIZE {
                return Err(A::Error::custom(format!(
                    "bundle body exceeds limit {MAX_BUNDLE_BODY_SIZE}"
                )))
            }
        }
        Ok(())
    }
}

// Checks the nested bundle of a body item at `depth`, if it has one. Items only decode from
// objects, so other values are left for the decode to reject.
struct ItemShape {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for ItemShape {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for ItemShape {
    type Value = ();

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a bundle item")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        while let Some(key) = map.next_key()? {
            match key {
                ShapeKey::Bundle => map.next_value_seed(BundleShape { depth: self.depth + 1 })?,
                _ => map.next_value::<IgnoredAny>().map(drop)?,
            }
        }
        Ok(())
    }
}

// The object keys that lead to nested bundles.
enum ShapeKey {
    Body,
    Bundle,
    Other,
}

impl<'de> Deserialize<'de> for ShapeKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_identifier(ShapeKeyVisitor)
    }
}

// Matches keys without allocating them.
struct ShapeKeyVisitor;

impl Visitor<'_> for ShapeKeyVisitor {
    type Value = ShapeKey;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a field name")
    }

    fn visit_str<E: serde::de::Error>(self, key: &str) -> Result<ShapeKey, E> {
        Ok(match key {
            "body" => ShapeKey::Body,
            "bundle" => ShapeKey::Bundle,
            _ => ShapeKey::Other,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rpc_types_mev::BundleItem;
    use jsonrpsee::types::{error::INVALID_PARAMS_CODE, Params};

    const TX: &str = r#"{"tx":"0x00","canRevert":false}"#;

    // An object-encoded bundle with `body`.
    fn bundle(body: &[String]) -> String {
        format!(r#"{{"version":"v0.1","inclusion":{{"block":"0x1"}},"body":[{}]}}"#, body.join(","))
    }

    // An array-encoded bundle with `body`.
    fn array_bundle(body: &[String]) -> String {
        format!(r#"["v0.1",{{"block":"0x1"}},[{}],null,null]"#, body.join(","))
    }

    // `depth` bundles nested through object-encoded items, the innermost holding one transaction.
    fn nested(depth: usize) -> String {
        (1..depth).fold(bundle(&[TX.to_string()]), |inner, _| {
            bundle(&[format!(r#"{{"bundle":{inner}}}"#)])
        })
    }

    fn txs(count: usize) -> Vec<String> {
        vec![TX.to_string(); count]
    }

    fn parse(input: &str) -> Result<MevSendBundle, serde_json::Error> {
        serde_json::from_str::<BoundedMevSendBundle>(input).map(|bundle| bundle.0)
    }

    #[test]
    fn accepts_bundles_at_limits() {
        for input in [bundle(&txs(MAX_BUNDLE_BODY_SIZE)), nested(MAX_NESTED_BUNDLE_DEPTH)] {
            let expected = serde_json::from_str::<MevSendBundle>(&input).unwrap();
            assert_eq!(parse(&input).unwrap(), expected);
        }

        let item = format!(r#"{{"bundle":{}}}"#, array_bundle(&txs(1)));
        let parsed = parse(&array_bundle(&[item])).unwrap();
        let BundleItem::Bundle { bundle } = &parsed.bundle_body[0] else { panic!("{parsed:?}") };
        assert_eq!(bundle.bundle_body.len(), 1);
    }

    #[test]
    fn rejects_oversized_body() {
        let input = bundle(&txs(MAX_BUNDLE_BODY_SIZE + 1));
        assert_eq!(
            parse(&input).unwrap_err().to_string(),
            "bundle body exceeds limit 50 at line 1 column 1686"
        );

        let nested =
            bundle(&[format!(r#"{{"bundle":{}}}"#, bundle(&txs(MAX_BUNDLE_BODY_SIZE + 1)))]);
        assert_eq!(
            parse(&nested).unwrap_err().to_string(),
            "bundle body exceeds limit 50 at line 1 column 1750"
        );
    }

    #[test]
    fn rejects_deep_nesting() {
        assert_eq!(
            parse(&nested(MAX_NESTED_BUNDLE_DEPTH + 1)).unwrap_err().to_string(),
            "bundle depth exceeds limit 5 at line 1 column 321"
        );
    }

    #[test]
    fn bounds_array_encoded_bundles() {
        assert_eq!(
            parse(&array_bundle(&txs(MAX_BUNDLE_BODY_SIZE + 1))).unwrap_err().to_string(),
            "bundle body exceeds limit 50 at line 1 column 1657"
        );

        let deep = (0..MAX_NESTED_BUNDLE_DEPTH).fold(array_bundle(&txs(1)), |inner, _| {
            array_bundle(&[format!(r#"{{"bundle":{inner}}}"#)])
        });
        assert_eq!(
            parse(&deep).unwrap_err().to_string(),
            "bundle depth exceeds limit 5 at line 1 column 176"
        );
    }

    // The scan only follows object-encoded items, which holds while items can't be arrays.
    #[test]
    fn items_do_not_decode_from_arrays() {
        for (item, column) in
            [(r#"["0x00",true]"#.to_string(), 68), (format!("[{}]", bundle(&txs(1))), 144)]
        {
            let err = serde_json::from_str::<MevSendBundle>(&bundle(&[item])).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("data did not match any variant of untagged enum BundleItem at line 1 column {column}")
            );
        }
    }

    #[test]
    fn rejects_rpc_params() {
        let params = format!("[{}]", bundle(&txs(MAX_BUNDLE_BODY_SIZE + 1)));
        let err = Params::new(Some(&params)).one::<BoundedMevSendBundle>().unwrap_err();
        assert_eq!(err.code(), INVALID_PARAMS_CODE);
        assert_eq!(err.message(), "bundle body exceeds limit 50 at line 1 column 1686");
    }
}
