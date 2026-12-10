//! Fuzz target for the sans-IO discv5 service.
//!
//! Run as ordinary tests with the seeds below, or as a fuzz target with `cargo test-fuzz`.

use reth_concurrency::sync::time::Instant;
use reth_discv5::{
    service::Service,
    wire::{encode_random_packet, HeaderMask, MIN_PACKET_SIZE},
    Config, Enr, ListenConfig, NodeId,
};
use secp256k1::SecretKey;
use std::net::{Ipv4Addr, SocketAddr};
use test_fuzz::test_fuzz;
use tokio::sync::mpsc;

/// Feeds `datagrams` from one unauthenticated sender to a fresh service.
///
/// Must never panic, and every datagram gets at most one response: a minimal WHOAREYOU.
#[test_fuzz]
fn fuzz_service_datagrams(datagrams: Vec<Vec<u8>>) {
    let key = SecretKey::from_secret_bytes([1; 32]).unwrap();
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 30303));
    let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(30303).build(&key).unwrap();
    let config = Config::builder(addr).listen_config(ListenConfig::from(addr)).build();
    let (events, _events) = mpsc::channel(16);
    let (commands, _commands) = mpsc::channel(16);
    let mut service = Service::new(key, enr, &config, events, commands.downgrade());
    let src = SocketAddr::from((Ipv4Addr::LOCALHOST, 9));
    let now = Instant::now();
    for mut datagram in datagrams {
        service.on_datagram(now, src, &mut datagram);
        assert!(service.outbox().len() <= 1);
        if let Some((to, packet)) = service.outbox().iter().next() {
            assert_eq!((to, packet.len()), (src, MIN_PACKET_SIZE));
        }
        service.clear_outbox();
    }
}

#[cfg_attr(all(feature = "fuzz", dst), reth_concurrency::test)]
#[cfg_attr(not(all(feature = "fuzz", dst)), test)]
fn service_seeds() {
    let local_id = NodeId::from(SecretKey::from_secret_bytes([1; 32]).unwrap().public_key());
    let mut random = Vec::new();
    encode_random_packet(&mut random, &HeaderMask::new(&local_id), &NodeId::random());
    fuzz_service_datagrams(vec![random.clone(), random, vec![0; 100], Vec::new()]);
}
