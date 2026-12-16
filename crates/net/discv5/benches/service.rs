//! Benchmarks for the sans-IO discv5 service: two services wired back to back in memory.
//!
//! `ping_pong` measures a request round trip over an established session, i.e. the per-packet
//! cost of the service on top of the codec. `handshake` measures a PING to a node without a
//! session: random packet, WHOAREYOU, handshake, PONG and the responder's liveness PING.

#![allow(missing_docs)]

use criterion::{criterion_group, criterion_main, Criterion};
use reth_concurrency::sync::time::Instant;
use reth_discv5::{
    service::{Command, Event, Service},
    Config, Enr, ListenConfig,
};
use secp256k1::SecretKey;
use std::net::{Ipv4Addr, SocketAddr};
use tokio::sync::{mpsc, oneshot};

/// A service with its channels.
struct Node {
    service: Service,
    addr: SocketAddr,
    events: mpsc::Receiver<Event>,
    _commands: mpsc::Sender<Command>,
}

impl Node {
    fn new(port: u16) -> Self {
        let key = SecretKey::new(&mut rand::rng());
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let enr = Enr::builder().ip4(Ipv4Addr::LOCALHOST).udp4(port).build(&key).unwrap();
        let config = Config::builder(addr)
            .listen_config(ListenConfig::from(addr))
            .disable_enr_update()
            .build();
        let (events_tx, events) = mpsc::channel(1024);
        let (commands, _) = mpsc::channel(1);
        let service = Service::new(key, enr, &config, events_tx, commands.downgrade());
        Self { service, addr, events, _commands: commands }
    }
}

/// Delivers packets between `a` and `b` until both outboxes are empty.
fn settle(a: &mut Node, b: &mut Node, now: Instant, buf: &mut Vec<u8>) {
    while flush(a, b, now, buf) | flush(b, a, now, buf) {
        while a.events.try_recv().is_ok() || b.events.try_recv().is_ok() {}
    }
}

/// Delivers the packets of `from` to `to`, returns whether there were any.
fn flush(from: &mut Node, to: &mut Node, now: Instant, buf: &mut Vec<u8>) -> bool {
    for (_, packet) in from.service.outbox().iter() {
        buf.clear();
        buf.extend_from_slice(packet);
        to.service.on_datagram(now, from.addr, buf);
    }
    let sent = !from.service.outbox().is_empty();
    from.service.clear_outbox();
    sent
}

fn ping(a: &mut Node, b: &mut Node, now: Instant, buf: &mut Vec<u8>) {
    let (callback, mut rx) = oneshot::channel();
    let enr = b.service.local_enr();
    a.service.on_command(now, Command::Ping { enr, callback: Some(callback) });
    settle(a, b, now, buf);
    rx.try_recv().unwrap().unwrap();
}

fn service(c: &mut Criterion) {
    let mut group = c.benchmark_group("discv5_service");
    let now = Instant::now();
    let mut buf = Vec::new();

    let (mut a, mut b) = (Node::new(30001), Node::new(30002));
    ping(&mut a, &mut b, now, &mut buf);
    group.bench_function("ping_pong", |bench| bench.iter(|| ping(&mut a, &mut b, now, &mut buf)));

    let mut responder = Node::new(30002);
    group.bench_function("handshake", |bench| {
        bench.iter_batched(
            || Node::new(30001),
            |mut initiator| ping(&mut initiator, &mut responder, now, &mut buf),
            criterion::BatchSize::SmallInput,
        )
    });
    group.finish();
}

criterion_group!(benches, service);
criterion_main!(benches);
