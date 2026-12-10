//! Interface between node identification on protocol version 5 and 4. Specifically, between types
//! [`enr::NodeId`] and [`PeerId`].

use enr::{Enr, NodeId};
use reth_network_peers::{id2pk, pk2id, PeerId};
use secp256k1::SecretKey;

/// Returns the discv4 [`PeerId`] of the public key of an [`Enr`]. Note: conversion from discv5 ID
/// to discv4 ID is not possible.
pub fn enr_to_discv4_id(enr: &Enr<SecretKey>) -> PeerId {
    pk2id(&enr.public_key())
}

/// Converts a [`PeerId`] to a [`enr::NodeId`].
pub fn discv4_id_to_discv5_id(peer_id: PeerId) -> Result<NodeId, secp256k1::Error> {
    Ok(id2pk(peer_id)?.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rlp::Encodable;
    use reth_chainspec::{EthereumHardfork, MAINNET};
    use reth_network_peers::NodeRecord;

    #[test]
    fn discv5_discv4_id_conversion() {
        let sk = SecretKey::new(&mut rand::rng());
        let discv5_peer_id = NodeId::from(sk.public_key());

        // convert to discv4 id
        let discv4_peer_id = pk2id(&sk.public_key());
        // convert back to discv5 id
        let discv5_peer_id_from_discv4_peer_id = discv4_id_to_discv5_id(discv4_peer_id).unwrap();

        assert_eq!(discv5_peer_id, discv5_peer_id_from_discv4_peer_id)
    }

    #[test]
    fn conversion_to_node_record_from_enr() {
        const IP: &str = "::";
        const TCP_PORT: u16 = 30303;
        const UDP_PORT: u16 = 9000;

        let key = SecretKey::new(&mut rand::rng());

        let mut buf = Vec::new();
        let fork_id = MAINNET.hardfork_fork_id(EthereumHardfork::Frontier);
        fork_id.unwrap().encode(&mut buf);

        let enr = Enr::builder()
            .ip6(IP.parse().unwrap())
            .udp6(UDP_PORT)
            .tcp6(TCP_PORT)
            .build(&key)
            .unwrap();

        let node_record = NodeRecord::try_from(&enr).unwrap();

        assert_eq!(
            NodeRecord {
                address: IP.parse().unwrap(),
                tcp_port: TCP_PORT,
                udp_port: UDP_PORT,
                id: enr_to_discv4_id(&enr)
            },
            node_record
        )
    }
}
