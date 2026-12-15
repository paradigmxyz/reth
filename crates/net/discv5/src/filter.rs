//! Predicates to constrain peer lookups.

use std::collections::HashSet;

use enr::Enr;
use itertools::Itertools;
use secp256k1::SecretKey;

/// Outcome of applying filtering rules on node record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilterOutcome {
    /// ENR passes filter rules.
    Ok,
    /// ENR doesn't pass filter rules, for the given reason.
    Ignore {
        /// Reason for filtering out node record.
        reason: String,
    },
}

impl FilterOutcome {
    /// Returns `true` for [`FilterOutcome::Ok`].
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok)
    }
}

/// Filter requiring that peers not advertise kv-pairs using certain keys, e.g. b"eth2".
#[derive(Debug, Clone, Default)]
pub struct MustNotIncludeKeys {
    keys: HashSet<&'static [u8]>,
}

impl MustNotIncludeKeys {
    /// Returns a new instance that disallows node records with a kv-pair that has any of the given
    /// keys.
    pub fn new(disallow_keys: &[&'static [u8]]) -> Self {
        Self { keys: disallow_keys.iter().copied().collect() }
    }
}

impl MustNotIncludeKeys {
    /// Returns [`FilterOutcome::Ok`] if [`Enr`] has none of the disallowed keys.
    pub fn filter(&self, enr: &Enr<SecretKey>) -> FilterOutcome {
        if self.keys.iter().any(|key| enr.get_raw_rlp(key).is_some()) {
            return FilterOutcome::Ignore {
                reason: format!(
                    "{} forks not allowed",
                    self.keys.iter().map(|key| String::from_utf8_lossy(key)).format(",")
                ),
            }
        }

        FilterOutcome::Ok
    }

    /// Adds a key that must not be present for any kv-pair in a node record.
    pub fn add_disallowed_keys(&mut self, keys: &[&'static [u8]]) {
        self.keys.extend(keys);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NetworkStackId;
    use alloy_rlp::Bytes;

    #[test]
    fn must_not_include_key_filter() {
        // rig test

        let filter = MustNotIncludeKeys::new(&[NetworkStackId::ETH, NetworkStackId::ETH2]);

        // enr_1 advertises a fork from one of the keys configured in filter
        let sk = SecretKey::new(&mut rand::rng());
        let enr_1 = Enr::builder()
            .add_value_rlp(NetworkStackId::ETH as &[u8], Bytes::from("cancun"))
            .build(&sk)
            .unwrap();

        // enr_2 advertises a fork from one the other key configured in filter
        let sk = SecretKey::new(&mut rand::rng());
        let enr_2 = Enr::builder()
            .add_value_rlp(NetworkStackId::ETH2, Bytes::from("deneb"))
            .build(&sk)
            .unwrap();

        // test

        assert!(matches!(filter.filter(&enr_1), FilterOutcome::Ignore { .. }));
        assert!(matches!(filter.filter(&enr_2), FilterOutcome::Ignore { .. }));
    }
}
