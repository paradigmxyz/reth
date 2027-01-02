#![allow(missing_docs)]

use alloy_primitives::B256;
use criterion::{criterion_group, criterion_main, Criterion};
use reth_trie_common::{prefix_set::PrefixSetMut, Nibbles};
use std::hint::black_box;

fn make_key(seed: u64) -> B256 {
    let mut bytes = [0u8; 32];
    let mixed = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    bytes[0..8].copy_from_slice(&mixed.to_be_bytes());
    bytes[8..16].copy_from_slice(&seed.to_le_bytes());
    bytes[16..24].copy_from_slice(&(mixed ^ 0xA5A5_A5A5_A5A5_A5A5).to_be_bytes());
    bytes[24..32].copy_from_slice(&seed.wrapping_mul(0xBF58_476D_1CE4_E5B9).to_be_bytes());
    B256::from(bytes)
}

fn bench_prefix_set(c: &mut Criterion) {
    // 10,000 keys in the prefix set (typical large block / multi-block state root)
    let mut ps_mut = PrefixSetMut::with_capacity(10_000);
    for i in 0..10_000u64 {
        ps_mut.insert(Nibbles::unpack(make_key(i)));
    }
    let ps_base = ps_mut.freeze();

    // 1. Sequential 2-nibble prefixes (0x00..=0xff)
    let seq_prefixes: Vec<Nibbles> = (0u8..=255)
        .map(|b| Nibbles::from_nibbles_unchecked([b >> 4, b & 0x0f]))
        .collect();

    c.bench_function("prefix_set_contains_sequential_256", |b| {
        b.iter(|| {
            let mut ps = ps_base.clone();
            let mut hits = 0usize;
            for p in &seq_prefixes {
                if ps.contains(black_box(p)) {
                    hits += 1;
                }
            }
            black_box(hits)
        })
    });

    // 2. Queries past the end of the prefix set (prefix > last key)
    let mut small_max_mut = PrefixSetMut::with_capacity(5_000);
    for i in 0..5_000u64 {
        let mut bytes = make_key(i).0;
        bytes[0] &= 0x7f; // all keys in 0x00..0x7f
        small_max_mut.insert(Nibbles::unpack(B256::from(bytes)));
    }
    let ps_half = small_max_mut.freeze();
    let tail_prefixes: Vec<Nibbles> = (0x80u8..=0xff)
        .map(|b| Nibbles::from_nibbles_unchecked([b >> 4, b & 0x0f]))
        .collect();

    c.bench_function("prefix_set_contains_past_end_128", |b| {
        b.iter(|| {
            let mut ps = ps_half.clone();
            let mut hits = 0usize;
            for p in &tail_prefixes {
                if ps.contains(black_box(p)) {
                    hits += 1;
                }
            }
            black_box(hits)
        })
    });

    // 3. Non-sequential / random-order queries (e.g. proof target lookups)
    let random_prefixes: Vec<Nibbles> = (0..256u64)
        .map(|i| {
            let k = make_key(50_000 + i);
            Nibbles::from_nibbles_unchecked([k[0] >> 4, k[0] & 0x0f, k[1] >> 4, k[1] & 0x0f])
        })
        .collect();

    c.bench_function("prefix_set_contains_random_256", |b| {
        b.iter(|| {
            let mut ps = ps_base.clone();
            let mut hits = 0usize;
            for p in &random_prefixes {
                if ps.contains(black_box(p)) {
                    hits += 1;
                }
            }
            black_box(hits)
        })
    });

    // 4. contains_range sequential across 256 buckets
    let ranges: Vec<(Nibbles, Nibbles)> = (0u8..255)
        .map(|b| {
            (
                Nibbles::from_nibbles_unchecked([b >> 4, b & 0x0f]),
                Nibbles::from_nibbles_unchecked([(b + 1) >> 4, (b + 1) & 0x0f]),
            )
        })
        .collect();

    c.bench_function("prefix_set_contains_range_sequential_255", |b| {
        b.iter(|| {
            let mut ps = ps_base.clone();
            let mut hits = 0usize;
            for (start, end) in &ranges {
                if ps.contains_range(black_box(start..end)) {
                    hits += 1;
                }
            }
            black_box(hits)
        })
    });
}

criterion_group!(benches, bench_prefix_set);
criterion_main!(benches);
