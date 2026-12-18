use crate::{Capability, EthVersion, ProtocolVersion};
use alloy_rlp::{Decodable, Header, RlpEncodable};
use reth_codecs::add_arbitrary_tests;
use reth_network_peers::PeerId;
use reth_primitives_traits::constants::RETH_CLIENT_VERSION;

/// The default tcp port for p2p.
///
/// Note: this is the same as discovery port: `DEFAULT_DISCOVERY_PORT`
pub(crate) const DEFAULT_TCP_PORT: u16 = 30303;

use crate::protocol::Protocol;
#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

/// This is a superset of [`HelloMessage`] that provides additional protocol [Protocol] information
/// about the number of messages used by each capability in order to do proper message ID
/// multiplexing.
///
/// This type is required for the `p2p` handshake because the [`HelloMessage`] does not share the
/// number of messages used by each capability.
///
/// To get the encodable [`HelloMessage`] without the additional protocol information, use the
/// [`HelloMessageWithProtocols::message`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
pub struct HelloMessageWithProtocols {
    /// The version of the `p2p` protocol.
    pub protocol_version: ProtocolVersion,
    /// Specifies the client software identity, as a human-readable string (e.g.
    /// "Ethereum(++)/1.0.0").
    pub client_version: String,
    /// The list of supported capabilities and their versions.
    pub protocols: Vec<Protocol>,
    /// The port that the client is listening on, zero indicates the client is not listening.
    ///
    /// By default this is `30303` which is the same as the default discovery port.
    pub port: u16,
    /// The secp256k1 public key corresponding to the node's private key.
    pub id: PeerId,
}

impl HelloMessageWithProtocols {
    /// Starts a new `HelloMessageProtocolsBuilder`
    ///
    /// ```
    /// use reth_eth_wire::HelloMessageWithProtocols;
    /// use reth_network_peers::pk2id;
    /// use secp256k1::SecretKey;
    /// let secret_key = SecretKey::new(&mut rand::rng());
    /// let id = pk2id(&secret_key.public_key());
    /// let status = HelloMessageWithProtocols::builder(id).build();
    /// ```
    pub const fn builder(id: PeerId) -> HelloMessageBuilder {
        HelloMessageBuilder::new(id)
    }

    /// Returns the raw [`HelloMessage`] without the additional protocol information.
    #[inline]
    pub fn message(&self) -> HelloMessage {
        HelloMessage {
            protocol_version: self.protocol_version,
            client_version: self.client_version.clone(),
            capabilities: self.protocols.iter().map(|p| p.cap.clone()).collect(),
            port: self.port,
            id: self.id,
        }
    }

    /// Converts the type into a [`HelloMessage`] without the additional protocol information.
    pub fn into_message(self) -> HelloMessage {
        HelloMessage {
            protocol_version: self.protocol_version,
            client_version: self.client_version,
            capabilities: self.protocols.into_iter().map(|p| p.cap).collect(),
            port: self.port,
            id: self.id,
        }
    }

    /// Returns true if the set of protocols contains the given protocol.
    #[inline]
    pub fn contains_protocol(&self, protocol: &Protocol) -> bool {
        self.protocols.iter().any(|p| p.cap == protocol.cap)
    }

    /// Adds a new protocol to the set.
    ///
    /// Returns an error if the protocol already exists.
    #[inline]
    pub fn try_add_protocol(&mut self, protocol: Protocol) -> Result<(), Protocol> {
        if self.contains_protocol(&protocol) {
            Err(protocol)
        } else {
            self.protocols.push(protocol);
            Ok(())
        }
    }

    /// Toggles advertisement of the `snap/2` satellite protocol (EIP-8189).
    ///
    /// snap/2 is negotiated as an `RLPx` capability and rides alongside `eth` on the same
    /// connection. Disabling removes any advertised `snap` capability of any version.
    pub fn with_snap(mut self, enable: bool) -> Self {
        if enable {
            let _ = self.try_add_protocol(Protocol::snap_2());
        } else {
            self.protocols.retain(|p| p.cap.name != "snap");
        }
        self
    }

    /// Replaces every advertised `eth` capability with the given versions.
    ///
    /// The versions are placed first, in the given order. Other capabilities, such as `snap`, are
    /// kept. Use this to pin the `eth` versions instead of advertising
    /// [`EthVersion::ALL_VERSIONS`].
    pub fn set_eth_versions(&mut self, versions: impl IntoIterator<Item = EthVersion>) {
        self.protocols.retain(|p| p.cap.name != "eth");
        self.protocols.splice(0..0, versions.into_iter().map(Protocol::eth));
    }

    /// Builder variant of [`Self::set_eth_versions`].
    pub fn with_eth_versions(mut self, versions: impl IntoIterator<Item = EthVersion>) -> Self {
        self.set_eth_versions(versions);
        self
    }
}

/// Raw rlpx protocol message used in the `p2p` handshake, containing information about the
/// supported `RLPx` protocol version and capabilities.
///
/// Decoding ignores list elements after `id`, which the spec reserves for future versions (EIP-8).
///
/// See also <https://github.com/ethereum/devp2p/blob/master/rlpx.md#hello-0x00>
#[derive(Clone, Debug, PartialEq, Eq, RlpEncodable)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(any(test, feature = "arbitrary"), derive(arbitrary::Arbitrary))]
#[add_arbitrary_tests(rlp)]
pub struct HelloMessage {
    /// The version of the `p2p` protocol.
    pub protocol_version: ProtocolVersion,
    /// Specifies the client software identity, as a human-readable string (e.g.
    /// "Ethereum(++)/1.0.0").
    pub client_version: String,
    /// The list of supported capabilities and their versions.
    pub capabilities: Vec<Capability>,
    /// The port that the client is listening on, zero indicates the client is not listening.
    pub port: u16,
    /// The secp256k1 public key corresponding to the node's private key.
    pub id: PeerId,
}

// === impl HelloMessage ===

impl Decodable for HelloMessage {
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        let mut payload = Header::decode_bytes(buf, true)?;
        Ok(Self {
            protocol_version: Decodable::decode(&mut payload)?,
            client_version: Decodable::decode(&mut payload)?,
            capabilities: Decodable::decode(&mut payload)?,
            port: Decodable::decode(&mut payload)?,
            id: Decodable::decode(&mut payload)?,
        })
    }
}

impl HelloMessage {
    /// Starts a new `HelloMessageBuilder`
    ///
    /// ```
    /// use reth_eth_wire::HelloMessage;
    /// use reth_network_peers::pk2id;
    /// use secp256k1::SecretKey;
    /// let secret_key = SecretKey::new(&mut rand::rng());
    /// let id = pk2id(&secret_key.public_key());
    /// let status = HelloMessage::builder(id).build();
    /// ```
    pub const fn builder(id: PeerId) -> HelloMessageBuilder {
        HelloMessageBuilder::new(id)
    }
}

/// Builder for [`HelloMessageWithProtocols`]
#[derive(Debug)]
pub struct HelloMessageBuilder {
    /// The version of the `p2p` protocol.
    pub protocol_version: Option<ProtocolVersion>,
    /// Specifies the client software identity, as a human-readable string (e.g.
    /// "Ethereum(++)/1.0.0").
    pub client_version: Option<String>,
    /// The list of supported protocols.
    pub protocols: Option<Vec<Protocol>>,
    /// The port that the client is listening on, zero indicates the client is not listening.
    pub port: Option<u16>,
    /// The secp256k1 public key corresponding to the node's private key.
    pub id: PeerId,
}

// === impl HelloMessageBuilder ===

impl HelloMessageBuilder {
    /// Create a new builder to configure a [`HelloMessage`]
    pub const fn new(id: PeerId) -> Self {
        Self { protocol_version: None, client_version: None, protocols: None, port: None, id }
    }

    /// Sets the port the client is listening on
    pub const fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// Adds a new protocol to use.
    pub fn protocol(mut self, protocols: impl Into<Protocol>) -> Self {
        self.protocols.get_or_insert_with(Vec::new).push(protocols.into());
        self
    }

    /// Sets protocols to use.
    pub fn protocols(mut self, protocols: impl IntoIterator<Item = Protocol>) -> Self {
        self.protocols.get_or_insert_with(Vec::new).extend(protocols);
        self
    }

    /// Sets client version.
    pub fn client_version(mut self, client_version: impl Into<String>) -> Self {
        self.client_version = Some(client_version.into());
        self
    }

    /// Sets protocol version.
    pub const fn protocol_version(mut self, protocol_version: ProtocolVersion) -> Self {
        self.protocol_version = Some(protocol_version);
        self
    }

    /// Consumes the type and returns the configured [`HelloMessage`]
    ///
    /// Unset fields will be set to their default values:
    /// - `protocol_version`: [`ProtocolVersion::V5`]
    /// - `client_version`: [`RETH_CLIENT_VERSION`]
    /// - `capabilities`: [`EthVersion::ALL_VERSIONS`]
    pub fn build(self) -> HelloMessageWithProtocols {
        let Self { protocol_version, client_version, protocols, port, id } = self;
        HelloMessageWithProtocols {
            protocol_version: protocol_version.unwrap_or_default(),
            client_version: client_version.unwrap_or_else(|| RETH_CLIENT_VERSION.to_string()),
            protocols: protocols.unwrap_or_else(|| {
                EthVersion::ALL_VERSIONS.iter().copied().map(Into::into).collect()
            }),
            port: port.unwrap_or(DEFAULT_TCP_PORT),
            id,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        p2pstream::P2PMessage, protocol::Protocol, Capability, EthVersion, HelloMessage,
        HelloMessageWithProtocols, ProtocolVersion,
    };
    use alloy_rlp::{Decodable, Encodable, Header, EMPTY_STRING_CODE};
    use reth_network_peers::pk2id;
    use secp256k1::SecretKey;

    #[test]
    fn test_hello_encoding_round_trip() {
        let secret_key = SecretKey::new(&mut rand::rng());
        let id = pk2id(&secret_key.public_key());
        let hello = P2PMessage::Hello(HelloMessage {
            protocol_version: ProtocolVersion::V5,
            client_version: "reth/0.1.0".to_string(),
            capabilities: vec![Capability::new_static("eth", EthVersion::Eth67 as usize)],
            port: 30303,
            id,
        });

        let mut hello_encoded = Vec::new();
        hello.encode(&mut hello_encoded);

        let hello_decoded = P2PMessage::decode(&mut &hello_encoded[..]).unwrap();

        assert_eq!(hello, hello_decoded);
    }

    #[test]
    fn hello_encoding_length() {
        let secret_key = SecretKey::new(&mut rand::rng());
        let id = pk2id(&secret_key.public_key());
        let hello = P2PMessage::Hello(HelloMessage {
            protocol_version: ProtocolVersion::V5,
            client_version: "reth/0.1.0".to_string(),
            capabilities: vec![Capability::new_static("eth", EthVersion::Eth67 as usize)],
            port: 30303,
            id,
        });

        let mut hello_encoded = Vec::new();
        hello.encode(&mut hello_encoded);

        assert_eq!(hello_encoded.len(), hello.length());
    }
    //TODO: add test for eth70 here once we have fully support it

    #[test]
    fn test_default_protocols_still_include_eth69() {
        // ensure that older eth/69 remains advertised for compatibility
        let secret_key = SecretKey::new(&mut rand::rng());
        let id = pk2id(&secret_key.public_key());
        let hello = HelloMessageWithProtocols::builder(id).build();

        let has_eth69 = hello
            .protocols
            .iter()
            .any(|p| p.cap.name == "eth" && p.cap.version == EthVersion::Eth69 as usize);
        assert!(has_eth69, "Default protocols should include Eth69");
    }

    #[test]
    fn hello_message_id_prefix() {
        // ensure that the hello message id is prefixed
        let secret_key = SecretKey::new(&mut rand::rng());
        let id = pk2id(&secret_key.public_key());
        let hello = P2PMessage::Hello(HelloMessage {
            protocol_version: ProtocolVersion::V5,
            client_version: "reth/0.1.0".to_string(),
            capabilities: vec![Capability::new_static("eth", EthVersion::Eth67 as usize)],
            port: 30303,
            id,
        });

        let mut hello_encoded = Vec::new();
        hello.encode(&mut hello_encoded);

        // zero is encoded as 0x80, the empty string code in RLP
        assert_eq!(hello_encoded[0], EMPTY_STRING_CODE);
    }

    #[test]
    fn hello_decode_ignores_extra_fields() {
        // EIP-8: additional list elements must be ignored
        let secret_key = SecretKey::new(&mut rand::rng());
        let hello = HelloMessage {
            protocol_version: ProtocolVersion::V5,
            client_version: "reth/0.1.0".to_string(),
            capabilities: vec![Capability::new_static("eth", EthVersion::Eth68 as usize)],
            port: 30303,
            id: pk2id(&secret_key.public_key()),
        };

        let mut payload = Vec::new();
        hello.protocol_version.encode(&mut payload);
        hello.client_version.encode(&mut payload);
        hello.capabilities.encode(&mut payload);
        hello.port.encode(&mut payload);
        hello.id.encode(&mut payload);
        42u8.encode(&mut payload);
        "future".encode(&mut payload);

        let mut encoded = Vec::new();
        Header { list: true, payload_length: payload.len() }.encode(&mut encoded);
        encoded.extend_from_slice(&payload);
        encoded.push(0xff);

        let mut buf = encoded.as_slice();
        assert_eq!(HelloMessage::decode(&mut buf).unwrap(), hello);
        assert_eq!(buf, [0xff]);
    }

    #[test]
    fn set_eth_versions_keeps_other_capabilities() {
        let id = pk2id(&SecretKey::new(&mut rand::rng()).public_key());
        let mut hello = HelloMessageWithProtocols::builder(id).build().with_snap(true);
        // An `eth` version reth doesn't know is replaced too.
        hello.protocols.push(Protocol::new(Capability::new_static("eth", 99), 17));
        hello.set_eth_versions([EthVersion::Eth70, EthVersion::Eth69]);

        let caps: Vec<_> = hello.protocols.iter().map(|p| p.cap.clone()).collect();
        assert_eq!(caps, [Capability::eth_70(), Capability::eth_69(), Capability::snap_2()]);
    }
}
