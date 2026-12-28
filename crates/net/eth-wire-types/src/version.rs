//! Support for representing the version of the `eth`

use crate::alloc::string::ToString;
use alloc::string::String;
use alloy_rlp::{Decodable, Encodable, Error as RlpError};
use bytes::BufMut;
use core::{fmt, str::FromStr};
use derive_more::Display;
use reth_codecs_derive::add_arbitrary_tests;

/// Error thrown when failed to parse a valid [`EthVersion`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("Unknown eth protocol version: {0}")]
pub struct ParseVersionError(String);

/// The `eth` protocol version.
#[repr(u8)]
#[derive(Clone, Copy, Debug, Hash, PartialEq, Eq, PartialOrd, Ord, Display)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
pub enum EthVersion {
    /// The `eth` protocol version 66.
    Eth66 = 66,
    /// The `eth` protocol version 67.
    Eth67 = 67,
    /// The `eth` protocol version 68.
    Eth68 = 68,
    /// The `eth` protocol version 69.
    Eth69 = 69,
    /// The `eth` protocol version 70.
    ///
    /// [EIP-7975](https://eips.ethereum.org/EIPS/eip-7975) adds partial block receipt
    /// lists by extending `GetReceipts` and `Receipts` with pagination fields.
    Eth70 = 70,
    /// The `eth` protocol version 71.
    ///
    /// [EIP-8159](https://eips.ethereum.org/EIPS/eip-8159) adds block access list
    /// exchange with `GetBlockAccessLists` and `BlockAccessLists`.
    Eth71 = 71,
    /// The `eth` protocol version 72.
    ///
    /// [EIP-8070](https://eips.ethereum.org/EIPS/eip-8070) adds sparse blobpool
    /// support by extending `NewPooledTransactionHashes` with `cell_mask` and adding
    /// `GetCells` and `Cells`.
    Eth72 = 72,
    /// Indexed cell requests and responses ([EIP-8408](https://eips.ethereum.org/EIPS/eip-8408)).
    Eth73 = 73,
}

impl EthVersion {
    /// The latest eth version advertised by default. eth/72 is opt-in.
    pub const LATEST: Self = Self::Eth71;

    /// The eth versions advertised by default, newest first. eth/72 is opt-in.
    pub const ALL_VERSIONS: &'static [Self] =
        &[Self::Eth71, Self::Eth70, Self::Eth69, Self::Eth68, Self::Eth67, Self::Eth66];

    /// Returns true if the version is eth/66
    pub const fn is_eth66(&self) -> bool {
        matches!(self, Self::Eth66)
    }

    /// Returns true if the version is eth/67
    pub const fn is_eth67(&self) -> bool {
        matches!(self, Self::Eth67)
    }

    /// Returns true if the version is eth/68
    pub const fn is_eth68(&self) -> bool {
        matches!(self, Self::Eth68)
    }

    /// Returns true if the version carries eth/68 transaction announcement metadata.
    pub const fn has_eth68_metadata(&self) -> bool {
        matches!(
            self,
            Self::Eth68 | Self::Eth69 | Self::Eth70 | Self::Eth71 | Self::Eth72 | Self::Eth73
        )
    }

    /// Returns true if the version is eth/69
    pub const fn is_eth69(&self) -> bool {
        matches!(self, Self::Eth69)
    }

    /// Returns true if the version is eth/70
    pub const fn is_eth70(&self) -> bool {
        matches!(self, Self::Eth70)
    }

    /// Returns true if the version is eth/71
    pub const fn is_eth71(&self) -> bool {
        matches!(self, Self::Eth71)
    }

    /// Returns true if the version is eth/72
    pub const fn is_eth72(&self) -> bool {
        matches!(self, Self::Eth72)
    }

    /// Returns true if the version is eth/73.
    pub const fn is_eth73(&self) -> bool {
        matches!(self, Self::Eth73)
    }

    /// Returns true if the version is eth/69 or newer.
    pub const fn is_eth69_or_newer(&self) -> bool {
        matches!(self, Self::Eth69 | Self::Eth70 | Self::Eth71 | Self::Eth72 | Self::Eth73)
    }

    /// Returns true if the version is eth/72 or newer.
    pub const fn is_eth72_or_newer(&self) -> bool {
        *self as u8 >= Self::Eth72 as u8
    }
}

/// RLP encodes `EthVersion` as a single byte (66-73).
impl Encodable for EthVersion {
    fn encode(&self, out: &mut dyn BufMut) {
        (*self as u8).encode(out)
    }

    fn length(&self) -> usize {
        (*self as u8).length()
    }
}

/// RLP decodes a single byte into `EthVersion`.
/// Returns error if byte is not a valid version (66-73).
impl Decodable for EthVersion {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let version = u8::decode(buf)?;
        Self::try_from(version).map_err(|_| RlpError::Custom("invalid eth version"))
    }
}

/// Allow for converting from a `&str` to an `EthVersion`.
///
/// # Example
/// ```
/// use reth_eth_wire_types::EthVersion;
///
/// let version = EthVersion::try_from("67").unwrap();
/// assert_eq!(version, EthVersion::Eth67);
/// ```
impl TryFrom<&str> for EthVersion {
    type Error = ParseVersionError;

    #[inline]
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        match s {
            "66" => Ok(Self::Eth66),
            "67" => Ok(Self::Eth67),
            "68" => Ok(Self::Eth68),
            "69" => Ok(Self::Eth69),
            "70" => Ok(Self::Eth70),
            "71" => Ok(Self::Eth71),
            "72" => Ok(Self::Eth72),
            "73" => Ok(Self::Eth73),
            _ => Err(ParseVersionError(s.to_string())),
        }
    }
}

/// Allow for converting from a u8 to an `EthVersion`.
///
/// # Example
/// ```
/// use reth_eth_wire_types::EthVersion;
///
/// let version = EthVersion::try_from(67).unwrap();
/// assert_eq!(version, EthVersion::Eth67);
/// ```
impl TryFrom<u8> for EthVersion {
    type Error = ParseVersionError;

    #[inline]
    fn try_from(u: u8) -> Result<Self, Self::Error> {
        match u {
            66 => Ok(Self::Eth66),
            67 => Ok(Self::Eth67),
            68 => Ok(Self::Eth68),
            69 => Ok(Self::Eth69),
            70 => Ok(Self::Eth70),
            71 => Ok(Self::Eth71),
            72 => Ok(Self::Eth72),
            73 => Ok(Self::Eth73),
            _ => Err(ParseVersionError(u.to_string())),
        }
    }
}

impl FromStr for EthVersion {
    type Err = ParseVersionError;

    #[inline]
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::try_from(s)
    }
}

impl From<EthVersion> for u8 {
    #[inline]
    fn from(v: EthVersion) -> Self {
        v as Self
    }
}

impl From<EthVersion> for &'static str {
    #[inline]
    fn from(v: EthVersion) -> &'static str {
        match v {
            EthVersion::Eth66 => "66",
            EthVersion::Eth67 => "67",
            EthVersion::Eth68 => "68",
            EthVersion::Eth69 => "69",
            EthVersion::Eth70 => "70",
            EthVersion::Eth71 => "71",
            EthVersion::Eth72 => "72",
            EthVersion::Eth73 => "73",
        }
    }
}

/// `RLPx` `p2p` protocol version
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub enum ProtocolVersion {
    /// `p2p` version 4
    V4 = 4,
    /// `p2p` version 5
    #[default]
    V5 = 5,
}

impl fmt::Display for ProtocolVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "v{}", *self as u8)
    }
}

impl Encodable for ProtocolVersion {
    fn encode(&self, out: &mut dyn BufMut) {
        (*self as u8).encode(out)
    }
    fn length(&self) -> usize {
        // the version should be a single byte
        (*self as u8).length()
    }
}

/// RLP decodes a single byte into `ProtocolVersion`.
///
/// A version above 5 decodes as [`ProtocolVersion::V5`], the highest version spoken here: the
/// devp2p spec requires ignoring any difference in protocol version for forward compatibility.
impl Decodable for ProtocolVersion {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let version = u8::decode(buf)?;
        match version {
            4 => Ok(Self::V4),
            5.. => Ok(Self::V5),
            _ => Err(RlpError::Custom("unknown p2p protocol version")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rlp::{Decodable, Error as RlpError};
    use test_case::test_case;

    #[test_case("66" => EthVersion::Eth66)]
    #[test_case("67" => EthVersion::Eth67)]
    #[test_case("68" => EthVersion::Eth68)]
    #[test_case("69" => EthVersion::Eth69)]
    #[test_case("70" => EthVersion::Eth70)]
    #[test_case("71" => EthVersion::Eth71)]
    #[test_case("72" => EthVersion::Eth72)]
    #[test_case("73" => EthVersion::Eth73)]
    fn test_eth_version_from_str(s: &str) -> EthVersion {
        let version = EthVersion::try_from(s).unwrap();
        assert_eq!(s.parse(), Ok(version));
        assert_eq!(<&str>::from(version), s);
        version
    }

    #[test]
    fn test_has_eth68_metadata() {
        assert!(!EthVersion::Eth66.has_eth68_metadata());
        assert!(!EthVersion::Eth67.has_eth68_metadata());
        assert!(EthVersion::Eth68.has_eth68_metadata());
        assert!(EthVersion::Eth69.has_eth68_metadata());
        assert!(EthVersion::Eth70.has_eth68_metadata());
        assert!(EthVersion::Eth71.has_eth68_metadata());
        assert!(EthVersion::Eth72.has_eth68_metadata());
        assert!(EthVersion::Eth73.has_eth68_metadata());
    }

    #[test]
    fn test_is_eth72_or_newer() {
        assert!(!EthVersion::Eth71.is_eth72_or_newer());
        assert!(EthVersion::Eth72.is_eth72_or_newer());
        assert!(EthVersion::Eth73.is_eth72_or_newer());
        assert!(EthVersion::Eth73.is_eth73());
        assert!(EthVersion::Eth73.is_eth69_or_newer());
    }

    #[test_case(65 => Err(RlpError::Custom("invalid eth version")))]
    #[test_case(66 => Ok(EthVersion::Eth66))]
    #[test_case(67 => Ok(EthVersion::Eth67))]
    #[test_case(68 => Ok(EthVersion::Eth68))]
    #[test_case(69 => Ok(EthVersion::Eth69))]
    #[test_case(70 => Ok(EthVersion::Eth70))]
    #[test_case(71 => Ok(EthVersion::Eth71))]
    #[test_case(72 => Ok(EthVersion::Eth72))]
    #[test_case(73 => Ok(EthVersion::Eth73))]
    fn test_eth_version_rlp(version: u8) -> alloy_rlp::Result<EthVersion> {
        let decoded = EthVersion::decode(&mut &alloy_rlp::encode(version)[..]);
        // A known version encodes back to the single byte it was decoded from.
        if let Ok(decoded) = decoded {
            assert_eq!(alloy_rlp::encode(decoded), [version]);
        }
        decoded
    }

    #[test_case(3 => Err(RlpError::Custom("unknown p2p protocol version")); "below v4")]
    #[test_case(4 => Ok(ProtocolVersion::V4); "v4")]
    #[test_case(5 => Ok(ProtocolVersion::V5); "v5")]
    #[test_case(6 => Ok(ProtocolVersion::V5); "v6")]
    #[test_case(u8::MAX => Ok(ProtocolVersion::V5); "max")]
    fn test_protocol_version_rlp_decode(version: u8) -> alloy_rlp::Result<ProtocolVersion> {
        ProtocolVersion::decode(&mut &alloy_rlp::encode(version)[..])
    }
}
