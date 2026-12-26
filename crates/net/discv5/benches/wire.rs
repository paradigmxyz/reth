//! Benchmarks for the discv5 wire codec.
//!
//! Every received datagram is unmasked and decrypted before any service level checks run, and
//! every handshake costs the signature and key agreement measured here.

#![allow(missing_docs)]

use criterion::{criterion_group, criterion_main, Criterion};
use reth_discv5::{
    wire::{
        decode_packet, encode_handshake_packet, encode_message_packet, encode_whoareyou_packet,
        ChallengeData, HeaderMask, Message, PacketKind, Records, RequestId, Session,
        MAX_MESSAGE_SIZE,
    },
    Enr, NodeId,
};
use secp256k1::{PublicKey, SecretKey};
use std::{borrow::Cow, hint::black_box, net::Ipv4Addr};

/// A node identity.
struct Node {
    key: SecretKey,
    pubkey: PublicKey,
    id: NodeId,
    mask: HeaderMask,
}

impl Node {
    fn random() -> Self {
        let key = SecretKey::new(&mut rand::rng());
        let pubkey = PublicKey::from_secret_key(&key);
        let id = NodeId::from(pubkey);
        Self { key, pubkey, id, mask: HeaderMask::new(&id) }
    }
}

/// Returns a record as close to the 300 byte limit as padding allows.
fn max_size_record() -> Enr<SecretKey> {
    let key = SecretKey::new(&mut rand::rng());
    (0..300)
        .rev()
        .find_map(|pad| {
            Enr::builder()
                .ip4(Ipv4Addr::LOCALHOST)
                .udp4(30303)
                .add_value(b"pad", &alloy_primitives::Bytes::from(vec![0xab; pad]))
                .build(&key)
                .ok()
        })
        .unwrap()
}

/// Runs a handshake from `a` to `b` and returns both sessions, the challenge data and the
/// initiator's handshake fields.
fn handshake(a: &Node, b: &Node) -> (Session, Session, ChallengeData, [u8; 64], [u8; 33]) {
    let mut buf = Vec::new();
    let challenge = encode_whoareyou_packet(&mut buf, &a.mask, &[1; 12], 0);
    let PacketKind::WhoAreYou { challenge_data, .. } =
        decode_packet(&a.mask, &mut buf).unwrap().kind
    else {
        unreachable!()
    };
    let (mut initiator, proof) =
        Session::initiator(&a.key, &a.id, &b.id, &b.pubkey, &challenge_data);
    buf.clear();
    let ping = Message::Ping { request_id: RequestId::random(), enr_seq: 1 };
    encode_handshake_packet(&mut buf, &b.mask, &a.id, &mut initiator, &proof, None, &ping).unwrap();
    let PacketKind::Handshake { id_signature, ephemeral_pubkey, .. } =
        decode_packet(&b.mask, &mut buf).unwrap().kind
    else {
        unreachable!()
    };
    let id_signature = <[u8; 64]>::try_from(id_signature).unwrap();
    let ephemeral_pubkey = <[u8; 33]>::try_from(ephemeral_pubkey).unwrap();
    let recipient = Session::recipient(
        &b.key,
        &b.id,
        &a.id,
        &a.pubkey,
        &challenge,
        &id_signature,
        &ephemeral_pubkey,
    )
    .unwrap();
    (initiator, recipient, challenge, id_signature, ephemeral_pubkey)
}

/// Decodes, decrypts and decodes the message of `datagram`, the records of NODES included,
/// copying it into `buf` first since decoding works in place.
fn receive(mask: &HeaderMask, session: &Session, datagram: &[u8], buf: &mut [u8]) -> usize {
    let buf = &mut buf[..datagram.len()];
    buf.copy_from_slice(datagram);
    let packet = decode_packet(mask, buf).unwrap();
    let plaintext = session
        .decrypt_in_place(&packet.nonce, packet.authenticated_data, packet.ciphertext)
        .unwrap();
    match Message::decode(plaintext).unwrap() {
        Message::Nodes { records, .. } => records.into_decoded().len(),
        _ => 0,
    }
}

fn wire(c: &mut Criterion) {
    let (a, b) = (Node::random(), Node::random());
    let (mut a_session, b_session, challenge, id_signature, ephemeral_pubkey) = handshake(&a, &b);
    let mut group = c.benchmark_group("discv5_wire");
    let mut out = Vec::with_capacity(1280);
    let mut buf = [0; 1280];

    let ping = Message::Ping { request_id: RequestId::random(), enr_seq: 42 };
    group.bench_function("encode/ping", |bench| {
        bench.iter(|| {
            out.clear();
            encode_message_packet(&mut out, &b.mask, &a.id, &mut a_session, black_box(&ping))
                .unwrap();
            black_box(out.len())
        })
    });

    out.clear();
    encode_message_packet(&mut out, &b.mask, &a.id, &mut a_session, &ping).unwrap();
    let ping_packet = out.clone();
    group.bench_function("decode/ping", |bench| {
        bench.iter(|| black_box(receive(&b.mask, &b_session, black_box(&ping_packet), &mut buf)))
    });

    let records = std::iter::repeat_with(max_size_record).take(4).collect::<Vec<_>>();
    let count = (1..=records.len())
        .rev()
        .find(|count| {
            Message::Nodes {
                request_id: RequestId::random(),
                total: 1,
                records: Records::Decoded(Cow::Borrowed(&records[..*count])),
            }
            .encoded_len() <=
                MAX_MESSAGE_SIZE
        })
        .unwrap();
    let nodes = Message::Nodes {
        request_id: RequestId::random(),
        total: 1,
        records: Records::Decoded(Cow::Borrowed(&records[..count])),
    };
    out.clear();
    encode_message_packet(&mut out, &b.mask, &a.id, &mut a_session, &nodes).unwrap();
    let nodes_packet = out.clone();
    assert_eq!(receive(&b.mask, &b_session, &nodes_packet, &mut buf), count);
    group.bench_function(format!("decode/nodes_{count}"), |bench| {
        bench.iter(|| black_box(receive(&b.mask, &b_session, black_box(&nodes_packet), &mut buf)))
    });

    group.bench_function("encode/whoareyou", |bench| {
        bench.iter(|| {
            out.clear();
            black_box(encode_whoareyou_packet(&mut out, &a.mask, black_box(&[1; 12]), 7))
        })
    });

    out.clear();
    encode_whoareyou_packet(&mut out, &a.mask, &[1; 12], 7);
    let whoareyou_packet = out.clone();
    group.bench_function("decode/whoareyou", |bench| {
        bench.iter(|| {
            let buf = &mut buf[..whoareyou_packet.len()];
            buf.copy_from_slice(black_box(&whoareyou_packet));
            black_box(decode_packet(&a.mask, buf).unwrap().nonce)
        })
    });

    group.bench_function("handshake/initiator", |bench| {
        bench.iter(|| black_box(Session::initiator(&a.key, &a.id, &b.id, &b.pubkey, &challenge)))
    });

    group.bench_function("handshake/recipient", |bench| {
        bench.iter(|| {
            black_box(
                Session::recipient(
                    &b.key,
                    &b.id,
                    &a.id,
                    &a.pubkey,
                    &challenge,
                    black_box(&id_signature),
                    black_box(&ephemeral_pubkey),
                )
                .unwrap(),
            )
        })
    });

    group.finish();
}

criterion_group!(benches, wire);
criterion_main!(benches);
