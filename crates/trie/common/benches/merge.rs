#![allow(missing_docs)]

use alloy_primitives::{B256, U256};
use criterion::{criterion_group, criterion_main, Criterion};
use reth_primitives_traits::Account;
use reth_trie_common::{
    updates::{StorageTrieUpdatesSorted, TrieUpdatesSorted},
    BranchNodeCompact, HashedPostStateSorted, HashedStorageSorted, Nibbles,
};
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

fn make_hashed_states(num_blocks: usize) -> Vec<HashedPostStateSorted> {
    (0..num_blocks)
        .map(|b| {
            let mut accounts = Vec::with_capacity(200);
            // 40 hot accounts shared across blocks + 160 unique accounts per block
            for i in 0..40u64 {
                accounts.push((
                    make_key(i + 1),
                    Some(Account {
                        nonce: (b as u64) + i,
                        balance: U256::from(b + 1),
                        bytecode_hash: None,
                    }),
                ));
            }
            for i in 0..160u64 {
                let id = 10_000 + (b as u64) * 160 + i;
                accounts.push((
                    make_key(id),
                    Some(Account { nonce: i, balance: U256::from(id), bytecode_hash: None }),
                ));
            }
            accounts.sort_unstable_by_key(|(k, _)| *k);

            let mut storages = alloy_primitives::map::B256Map::default();
            // 15 hot storage contracts + 60 single-block storage contracts
            for c in 0..75u64 {
                let addr = if c < 15 {
                    make_key(c + 1)
                } else {
                    make_key(1_000_000 + (b as u64) * 60 + (c - 15))
                };
                let mut slots = Vec::with_capacity(10);
                for s in 0..10u64 {
                    let slot_key = if c < 15 && s < 4 {
                        make_key(500 + s)
                    } else {
                        make_key(2_000_000 + (b as u64) * 1000 + c * 10 + s)
                    };
                    slots.push((slot_key, U256::from((b as u64) * 100 + s + 1)));
                }
                slots.sort_unstable_by_key(|(k, _)| *k);
                storages.insert(addr, HashedStorageSorted { storage_slots: slots });
            }

            HashedPostStateSorted::new(accounts, storages)
        })
        .collect()
}

fn make_trie_updates(num_blocks: usize) -> Vec<TrieUpdatesSorted> {
    let dummy_node = BranchNodeCompact::new(0b11, 0b11, 0b11, vec![B256::ZERO, B256::ZERO], None);
    (0..num_blocks)
        .map(|b| {
            let mut account_nodes = Vec::with_capacity(120);
            for i in 0..20u64 {
                account_nodes.push((Nibbles::unpack(make_key(i + 1)), Some(dummy_node.clone())));
            }
            for i in 0..100u64 {
                let id = 10_000 + (b as u64) * 100 + i;
                account_nodes.push((Nibbles::unpack(make_key(id)), Some(dummy_node.clone())));
            }
            account_nodes.sort_unstable_by_key(|(a, _)| *a);

            let mut storage_tries = alloy_primitives::map::B256Map::default();
            for c in 0..60u64 {
                let addr = if c < 12 {
                    make_key(c + 1)
                } else {
                    make_key(1_000_000 + (b as u64) * 60 + (c - 12))
                };
                let mut storage_nodes = Vec::with_capacity(8);
                for s in 0..8u64 {
                    let key = if c < 12 && s < 3 {
                        make_key(500 + s)
                    } else {
                        make_key(2_000_000 + (b as u64) * 1000 + c * 8 + s)
                    };
                    storage_nodes.push((Nibbles::unpack(key), Some(dummy_node.clone())));
                }
                storage_nodes.sort_unstable_by_key(|(a, _)| *a);
                storage_tries.insert(addr, StorageTrieUpdatesSorted { storage_nodes });
            }

            TrieUpdatesSorted::new(account_nodes, storage_tries)
        })
        .collect()
}

fn bench_merge(c: &mut Criterion) {
    let states_32 = make_hashed_states(32);
    let states_64 = make_hashed_states(64);
    let updates_32 = make_trie_updates(32);

    let batch_refs: Vec<&HashedPostStateSorted> = states_32.iter().collect();
    let mask_refs: Vec<&HashedPostStateSorted> = states_64[32..40].iter().collect();

    c.bench_function("hashed_post_state_merge_slice_32", |b| {
        b.iter(|| black_box(HashedPostStateSorted::merge_slice(black_box(&states_32))))
    });

    c.bench_function("hashed_post_state_merge_slice_64", |b| {
        b.iter(|| black_box(HashedPostStateSorted::merge_slice(black_box(&states_64))))
    });

    c.bench_function("hashed_post_state_disjointed_merge_32_8", |b| {
        b.iter(|| {
            black_box(HashedPostStateSorted::disjointed_merge_batch(
                black_box(&batch_refs),
                black_box(&mask_refs),
            ))
        })
    });

    c.bench_function("trie_updates_merge_iter_32", |b| {
        b.iter(|| black_box(TrieUpdatesSorted::merge_iter(black_box(&updates_32).iter())))
    });
}

criterion_group!(benches, bench_merge);
criterion_main!(benches);
