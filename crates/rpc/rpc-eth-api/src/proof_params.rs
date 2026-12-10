//! Bounded RPC input for `eth_getProof`, `eth_getMultiProof` and `eth_getStorageValues`.
//!
//! The wrappers apply the request caps while the params are decoded, so a request past a cap is
//! rejected at the first excess element instead of after every element is decoded.

use alloy_primitives::{Address, B256};
use alloy_serde::JsonStorageKey;
use reth_rpc_server_types::constants::{DEFAULT_MAX_PROOF_SLOTS, DEFAULT_MAX_STORAGE_VALUES_SLOTS};
use serde::{
    de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer, Serialize,
};
use std::{collections::HashMap, convert::Infallible, fmt, marker::PhantomData};

/// The storage keys of an `eth_getProof` request, decoded with at most [`DEFAULT_MAX_PROOF_SLOTS`]
/// keys.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundedStorageKeys(pub Vec<JsonStorageKey>);

impl From<Vec<JsonStorageKey>> for BoundedStorageKeys {
    fn from(keys: Vec<JsonStorageKey>) -> Self {
        Self(keys)
    }
}

impl<'de> Deserialize<'de> for BoundedStorageKeys {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut budget = Budget::new("storage key count", DEFAULT_MAX_PROOF_SLOTS);
        BoundedSeq::new(&mut budget).deserialize(deserializer).map(Self)
    }
}

/// The requests of an `eth_getStorageValues` call, decoded with at most
/// [`DEFAULT_MAX_STORAGE_VALUES_SLOTS`] slots across all addresses.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundedStorageRequests(pub HashMap<Address, Vec<JsonStorageKey>>);

impl From<HashMap<Address, Vec<JsonStorageKey>>> for BoundedStorageRequests {
    fn from(requests: HashMap<Address, Vec<JsonStorageKey>>) -> Self {
        Self(requests)
    }
}

impl<'de> Deserialize<'de> for BoundedStorageRequests {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(StorageRequestsVisitor)
    }
}

/// The targets of an `eth_getMultiProof` request, decoded with at most [`DEFAULT_MAX_PROOF_SLOTS`]
/// targets and at most [`DEFAULT_MAX_PROOF_SLOTS`] slots across all targets.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct BoundedProofTargets(pub Vec<(Address, Vec<B256>)>);

impl From<Vec<(Address, Vec<B256>)>> for BoundedProofTargets {
    fn from(targets: Vec<(Address, Vec<B256>)>) -> Self {
        Self(targets)
    }
}

impl<'de> Deserialize<'de> for BoundedProofTargets {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(ProofTargetsVisitor)
    }
}

/// The number of elements a request can still decode under one cap.
struct Budget {
    /// What the cap counts, used in the error message.
    name: &'static str,
    /// The cap.
    limit: usize,
    /// Elements left before the cap is reached.
    remaining: usize,
}

impl Budget {
    const fn new(name: &'static str, limit: usize) -> Self {
        Self { name, limit, remaining: limit }
    }

    fn exceeded<E: serde::de::Error>(&self) -> E {
        E::custom(format!("{} exceeds limit {}", self.name, self.limit))
    }
}

/// Rejects an element past a spent [`Budget`] before any of the element is read.
///
/// A sequence calls the seed only when another element is present, so a sequence that ends at
/// the cap still decodes.
struct Exceeded<'a>(&'a Budget);

impl<'de> DeserializeSeed<'de> for Exceeded<'_> {
    type Value = Infallible;

    fn deserialize<D: Deserializer<'de>>(self, _deserializer: D) -> Result<Self::Value, D::Error> {
        Err(self.0.exceeded())
    }
}

/// Decodes a sequence of `T`, charging one element of `budget` per element.
///
/// When the budget is spent, an element that follows rejects the request before it is read.
struct BoundedSeq<'a, T> {
    budget: &'a mut Budget,
    _marker: PhantomData<T>,
}

impl<'a, T> BoundedSeq<'a, T> {
    const fn new(budget: &'a mut Budget) -> Self {
        Self { budget, _marker: PhantomData }
    }
}

impl<'de, T: Deserialize<'de>> DeserializeSeed<'de> for BoundedSeq<'_, T> {
    type Value = Vec<T>;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de, T: Deserialize<'de>> Visitor<'de> for BoundedSeq<'_, T> {
    type Value = Vec<T>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut items = Vec::new();
        while self.budget.remaining > 0 {
            let Some(item) = seq.next_element()? else { return Ok(items) };
            self.budget.remaining -= 1;
            items.push(item);
        }
        seq.next_element_seed(Exceeded(self.budget))?;
        Ok(items)
    }
}

/// Decodes the `eth_getStorageValues` map with one slot budget shared by all addresses.
struct StorageRequestsVisitor;

impl<'de> Visitor<'de> for StorageRequestsVisitor {
    type Value = BoundedStorageRequests;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a map of addresses to storage keys")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut budget = Budget::new("total slot count", DEFAULT_MAX_STORAGE_VALUES_SLOTS);
        let mut requests = HashMap::new();
        while let Some(address) = map.next_key::<Address>()? {
            let slots = map.next_value_seed(BoundedSeq::new(&mut budget))?;
            requests.insert(address, slots);
        }
        Ok(BoundedStorageRequests(requests))
    }
}

/// Decodes the `eth_getMultiProof` targets with a target budget and a slot budget shared by all
/// targets.
struct ProofTargetsVisitor;

impl<'de> Visitor<'de> for ProofTargetsVisitor {
    type Value = BoundedProofTargets;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an array of proof targets")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let targets_budget = Budget::new("target count", DEFAULT_MAX_PROOF_SLOTS);
        let mut slots_budget = Budget::new("total slot count", DEFAULT_MAX_PROOF_SLOTS);
        let mut targets = Vec::new();
        while targets.len() < targets_budget.limit {
            let Some(target) = seq.next_element_seed(ProofTarget(&mut slots_budget))? else {
                return Ok(BoundedProofTargets(targets))
            };
            targets.push(target);
        }
        seq.next_element_seed(Exceeded(&targets_budget))?;
        Ok(BoundedProofTargets(targets))
    }
}

/// Decodes one `[address, [slot, ...]]` target, charging its slots to the shared budget.
struct ProofTarget<'a>(&'a mut Budget);

impl<'de> DeserializeSeed<'de> for ProofTarget<'_> {
    type Value = (Address, Vec<B256>);

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_tuple(2, self)
    }
}

impl<'de> Visitor<'de> for ProofTarget<'_> {
    type Value = (Address, Vec<B256>);

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("an [address, slots] tuple")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let address = seq.next_element()?.ok_or_else(|| A::Error::invalid_length(0, &self))?;
        let slots = seq
            .next_element_seed(BoundedSeq::new(self.0))?
            .ok_or_else(|| A::Error::invalid_length(1, &"an [address, slots] tuple"))?;
        Ok((address, slots))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsonrpsee_types::{error::ErrorObjectOwned, Params};

    /// Decodes `input` as the first positional param, like the RPC server does.
    fn parse<T: for<'de> Deserialize<'de>>(input: &str) -> Result<T, ErrorObjectOwned> {
        let params = format!("[{input}]");
        Params::new(Some(&params)).sequence().next::<T>()
    }

    fn assert_limit_err(err: ErrorObjectOwned, message: &str) {
        assert_eq!(err.code(), -32602);
        assert!(err.message().starts_with(message), "{}", err.message());
    }

    fn list(item: &str, count: usize) -> String {
        format!("[{}]", vec![item; count].join(","))
    }

    const ADDRESS: &str = r#""0x0000000000000000000000000000000000000001""#;
    const SLOT: &str = r#""0x0000000000000000000000000000000000000000000000000000000000000001""#;

    #[test]
    fn storage_keys_accept_limit() {
        let keys = parse::<BoundedStorageKeys>(&list("0", DEFAULT_MAX_PROOF_SLOTS)).unwrap();
        assert_eq!(keys.0.len(), DEFAULT_MAX_PROOF_SLOTS);
        assert!(parse::<BoundedStorageKeys>("[]").unwrap().0.is_empty());
    }

    #[test]
    fn storage_keys_reject_first_excess_key() {
        let err = parse::<BoundedStorageKeys>(&list("0", DEFAULT_MAX_PROOF_SLOTS + 1)).unwrap_err();
        assert_limit_err(err, "storage key count exceeds limit 1024");

        // The excess key is rejected before any of it is read: an unterminated, deeply nested
        // array after the cap fails on the cap, not on the nesting or the end of input.
        let input = format!("[{}{}", "0,".repeat(DEFAULT_MAX_PROOF_SLOTS), "[".repeat(10_000));
        let err = parse::<BoundedStorageKeys>(&input).unwrap_err();
        assert_limit_err(err, "storage key count exceeds limit 1024");
    }

    #[test]
    fn storage_keys_match_unbounded_decoding() {
        let input = format!("[0, \"0x1\", {SLOT}]");
        let bounded = parse::<BoundedStorageKeys>(&input).unwrap();
        let unbounded = parse::<Vec<JsonStorageKey>>(&input).unwrap();
        assert_eq!(bounded.0, unbounded);
        assert_eq!(
            serde_json::to_string(&bounded).unwrap(),
            serde_json::to_string(&unbounded).unwrap()
        );
    }

    #[test]
    fn storage_requests_share_one_budget() {
        let half = list("0", DEFAULT_MAX_STORAGE_VALUES_SLOTS / 2);
        let input = format!(
            r#"{{"0x0000000000000000000000000000000000000001":{half},"0x0000000000000000000000000000000000000002":{half}}}"#
        );
        let requests = parse::<BoundedStorageRequests>(&input).unwrap();
        assert_eq!(
            requests.0.values().map(Vec::len).sum::<usize>(),
            DEFAULT_MAX_STORAGE_VALUES_SLOTS
        );

        let input = format!(
            r#"{{"0x0000000000000000000000000000000000000001":{half},"0x0000000000000000000000000000000000000002":{}}}"#,
            list("0", DEFAULT_MAX_STORAGE_VALUES_SLOTS / 2 + 1)
        );
        let err = parse::<BoundedStorageRequests>(&input).unwrap_err();
        assert_limit_err(err, "total slot count exceeds limit 1024");
    }

    #[test]
    fn storage_requests_reject_one_large_address() {
        let input = format!(
            r#"{{"0x0000000000000000000000000000000000000001":{}}}"#,
            list("0", DEFAULT_MAX_STORAGE_VALUES_SLOTS + 1)
        );
        let err = parse::<BoundedStorageRequests>(&input).unwrap_err();
        assert_limit_err(err, "total slot count exceeds limit 1024");
    }

    #[test]
    fn proof_targets_accept_limits() {
        let target = format!("[{ADDRESS},[]]");
        let targets =
            parse::<BoundedProofTargets>(&list(&target, DEFAULT_MAX_PROOF_SLOTS)).unwrap();
        assert_eq!(targets.0.len(), DEFAULT_MAX_PROOF_SLOTS);

        let target = format!("[{ADDRESS},{}]", list(SLOT, DEFAULT_MAX_PROOF_SLOTS));
        let targets = parse::<BoundedProofTargets>(&format!("[{target}]")).unwrap();
        assert_eq!(targets.0[0].1.len(), DEFAULT_MAX_PROOF_SLOTS);
    }

    #[test]
    fn proof_targets_reject_excess_targets() {
        let target = format!("[{ADDRESS},[]]");
        let err =
            parse::<BoundedProofTargets>(&list(&target, DEFAULT_MAX_PROOF_SLOTS + 1)).unwrap_err();
        assert_limit_err(err, "target count exceeds limit 1024");

        // The excess target is rejected before any of it is read.
        let input = format!(
            "[{}{}",
            format!("{target},").repeat(DEFAULT_MAX_PROOF_SLOTS),
            "[".repeat(10_000)
        );
        let err = parse::<BoundedProofTargets>(&input).unwrap_err();
        assert_limit_err(err, "target count exceeds limit 1024");
    }

    #[test]
    fn proof_targets_reject_excess_slots_across_targets() {
        let half = list(SLOT, DEFAULT_MAX_PROOF_SLOTS / 2);
        let over = list(SLOT, DEFAULT_MAX_PROOF_SLOTS / 2 + 1);
        let input = format!("[[{ADDRESS},{half}],[{ADDRESS},{over}]]");
        let err = parse::<BoundedProofTargets>(&input).unwrap_err();
        assert_limit_err(err, "total slot count exceeds limit 1024");
    }

    #[test]
    fn proof_targets_match_unbounded_decoding() {
        let input = format!("[[{ADDRESS},[{SLOT}]],[{ADDRESS},[]]]");
        let bounded = parse::<BoundedProofTargets>(&input).unwrap();
        let unbounded = parse::<Vec<(Address, Vec<B256>)>>(&input).unwrap();
        assert_eq!(bounded.0, unbounded);
        assert_eq!(
            serde_json::to_string(&bounded).unwrap(),
            serde_json::to_string(&unbounded).unwrap()
        );
    }

    #[test]
    fn proof_targets_reject_malformed_target() {
        for input in [format!("[[{ADDRESS}]]"), format!("[[{ADDRESS},[],[]]]"), "[{}]".to_string()]
        {
            assert_eq!(parse::<BoundedProofTargets>(&input).unwrap_err().code(), -32602);
        }
    }
}
