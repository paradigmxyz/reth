//! Fuzz targets for the discv5 wire codec.
//!
//! Run as ordinary tests with the seeds below, or as fuzz targets with `cargo test-fuzz`.

use alloy_primitives::hex;
use reth_discv5::{
    wire::{decode_packet, HeaderMask, Message, PacketError, Records},
    NodeId,
};
use test_fuzz::test_fuzz;

/// Decodes `datagram` as a packet addressed to `local_id`.
///
/// Must never panic, and must leave unrecognized datagrams unmodified.
#[test_fuzz]
fn fuzz_decode_packet(local_id: [u8; 32], datagram: Vec<u8>) {
    let mask = HeaderMask::new(&NodeId::new(&local_id));
    let mut buf = datagram.clone();
    if matches!(decode_packet(&mask, &mut buf), Err(PacketError::Unrecognized)) {
        assert_eq!(buf, datagram);
    }
}

/// Decodes `plaintext` as a message.
///
/// Must never panic, and a decoded message must survive an encode/decode round trip. So must the
/// records of NODES, which the message holds undecoded, once they are decoded.
#[test_fuzz]
fn fuzz_decode_message(plaintext: Vec<u8>) {
    if let Ok(message) = Message::decode(&plaintext) {
        let mut encoded = Vec::new();
        message.encode(&mut encoded);
        assert_eq!(encoded.len(), message.encoded_len());
        assert_eq!(Message::decode(&encoded).unwrap(), message);

        // The round trip above copied the record list of NODES as it arrived.
        if let Message::Nodes { request_id, total, records } = message {
            let records = records.into_decoded();
            let message =
                Message::Nodes { request_id, total, records: Records::Decoded(records.clone()) };
            encoded.clear();
            message.encode(&mut encoded);
            assert_eq!(encoded.len(), message.encoded_len());
            let Ok(Message::Nodes { records: reencoded, .. }) = Message::decode(&encoded) else {
                panic!("decoded records do not encode as NODES")
            };
            assert_eq!(reencoded.into_decoded(), records);
        }
    }
}

#[test]
fn packet_seeds() {
    let node_b = hex!("bbbb9d047f0488c0b5a93c1c3f2d8bafc7c8ff337024a55434a0d0555de64db9");
    // The spec's ping message and WHOAREYOU vectors.
    fuzz_decode_packet(
        node_b,
        hex!(
            "00000000000000000000000000000000088b3d4342774649325f313964a39e55"
            "ea96c005ad52be8c7560413a7008f16c9e6d2f43bbea8814a546b7409ce783d3"
            "4c4f53245d08dab84102ed931f66d1492acb308fa1c6715b9d139b81acbdcc"
        )
        .to_vec(),
    );
    fuzz_decode_packet(
        node_b,
        hex!(
            "00000000000000000000000000000000088b3d434277464933a1ccc59f5967ad"
            "1d6035f15e528627dde75cd68292f9e6c27d6b66c8100a873fcbaed4e16b8d"
        )
        .to_vec(),
    );
    fuzz_decode_packet(node_b, vec![0; 100]);
}

#[test]
fn message_seeds() {
    for plaintext in [
        &hex!("01c6840000000102")[..],
        &hex!("02ca80018401020304821f90")[..],
        &hex!("03c780c582010081ff")[..],
        &hex!("04c38001c0")[..],
        &hex!("05c98083657468836b6579")[..],
        &hex!("06c3808180")[..],
    ] {
        assert!(Message::decode(plaintext).is_ok(), "invalid seed {}", hex::encode(plaintext));
        fuzz_decode_message(plaintext.to_vec());
    }

    // NODES with the example record of the ENR specification and a copy of it with a broken
    // signature: the record decoder accepts the first and rejects the second.
    let record = hex!(
        "f884b8407098ad865b00a582051940cb9cf36836572411a47278783077011599"
        "ed5cd16b76f2635f4e234738f30813a89eb9137e3e3df5266e3a1f11df72ecf1"
        "145ccb9c01826964827634826970847f00000189736563703235366b31a103ca"
        "634cae0d49acb401d8a4c6b6fe8c55b70d115bf400769cc1400f3258cd313883"
        "75647082765f"
    );
    let mut tampered = record;
    tampered[record.len() - 1] ^= 1;
    let plaintext = [&hex!("04f901118001f9010c")[..], &record, &tampered].concat();
    let Ok(Message::Nodes { records, .. }) = Message::decode(&plaintext) else {
        panic!("invalid seed {}", hex::encode(&plaintext))
    };
    assert_eq!(records.into_decoded().len(), 1);
    fuzz_decode_message(plaintext);
}
