#![allow(missing_docs, unreachable_pub)]
//! Throughput of batched Keccak-256 against one-at-a-time hashing, and of
//! [`HashedPostState::from_bundle_state`] on bundles of realistic sizes.
//!
//! Every batched variant is measured with each supported backend, so the gain of the SIMD
//! backends over the scalar fallback is visible on one machine.

use alloy_primitives::{keccak256, keccak256_uncached, Address, B256, U256};
use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use evm2::evm::AccountInfo;
use reth_trie_common::{
    bundle_state::{AccountStatus, BundleAccount, StorageSlot, StorageWithOriginalValues},
    keccak256_batch_with,
    keccak_batch::KeccakBackend,
    HashedPostState, HashedStorage, KeccakKeyHasher,
};
use std::hint::black_box;

fn backends() -> impl Iterator<Item = KeccakBackend> {
    KeccakBackend::ALL.into_iter().filter(|backend| backend.is_supported())
}

const fn backend_name(backend: KeccakBackend) -> &'static str {
    match backend {
        KeccakBackend::Scalar => "batch_scalar",
        KeccakBackend::Avx2 => "batch_avx2",
        KeccakBackend::Avx512 => "batch_avx512",
    }
}

fn inputs(count: usize, len: usize) -> Vec<Vec<u8>> {
    (0..count).map(|i| (0..len).map(|j| (i * 31 + j * 7) as u8).collect()).collect()
}

/// Hashes per second for independent inputs of one length.
fn throughput(c: &mut Criterion) {
    const COUNT: usize = 1024;
    let mut group = c.benchmark_group("keccak_throughput");
    group.throughput(Throughput::Elements(COUNT as u64));
    for len in [20, 32, 64, 110, 136, 300, 532] {
        let inputs = inputs(COUNT, len);
        let mut out = vec![B256::ZERO; COUNT];
        // Uncached, so repeating the same inputs measures hashing even with the global cache.
        group.bench_function(BenchmarkId::new("keccak256", len), |b| {
            b.iter(|| {
                for (input, out) in inputs.iter().zip(out.iter_mut()) {
                    *out = keccak256_uncached(black_box(input));
                }
                black_box(&out);
            })
        });
        for backend in backends() {
            group.bench_function(BenchmarkId::new(backend_name(backend), len), |b| {
                b.iter(|| {
                    backend.keccak256_batch_into(black_box(&inputs), &mut out);
                    black_box(&out);
                })
            });
        }
    }
    group.finish();
}

/// Cost of a few 32-byte keys at a time, where padding SIMD lanes may not pay off.
fn small_batches(c: &mut Criterion) {
    let mut group = c.benchmark_group("keccak_small_batches");
    for count in [1, 2, 3, 4, 5, 8] {
        let keys: Vec<B256> = (0..count).map(|i| B256::with_last_byte(i as u8)).collect();
        group.throughput(Throughput::Elements(count as u64));
        group.bench_function(BenchmarkId::new("keccak256", count), |b| {
            b.iter(|| {
                for key in black_box(&keys) {
                    black_box(keccak256_uncached(key));
                }
            })
        });
        for backend in backends() {
            group.bench_function(BenchmarkId::new(backend_name(backend), count), |b| {
                b.iter(|| {
                    backend.keccak256_batch_with(
                        black_box(&keys),
                        |key| **key,
                        |_, hash| {
                            black_box(hash);
                        },
                    );
                })
            });
        }
    }
    group.finish();
}

fn bundle(accounts: usize, slots: usize) -> Vec<(Address, BundleAccount)> {
    (0..accounts)
        .map(|i| {
            let mut address = Address::ZERO;
            address[..8].copy_from_slice(&(i as u64 + 1).to_be_bytes());
            let mut storage = StorageWithOriginalValues::default();
            for j in 0..slots {
                storage.insert(
                    U256::from(i * slots + j + 1),
                    StorageSlot { present_value: U256::from(j + 1), ..Default::default() },
                );
            }
            let info =
                AccountInfo { balance: U256::from(i), nonce: i as u64, ..Default::default() };
            let account = BundleAccount {
                status: AccountStatus::Changed,
                info: Some(info),
                storage,
                original_info: None,
            };
            (address, account)
        })
        .collect()
}

/// [`HashedPostState::from_bundle_state`] as it was before keys were hashed in batches.
fn from_bundle_state_unbatched<'a>(
    state: impl IntoIterator<Item = (&'a Address, &'a BundleAccount)>,
) -> HashedPostState {
    state
        .into_iter()
        .map(|(address, account)| {
            let hashed_address = keccak256(address);
            let hashed_account = account.info.as_ref().map(Into::into);
            let hashed_storage = HashedStorage::from_iter(
                account
                    .storage
                    .iter()
                    .map(|(slot, value)| (keccak256(B256::from(*slot)), value.present_value)),
            );
            (hashed_address, hashed_account, (!hashed_storage.is_empty()).then_some(hashed_storage))
        })
        .collect()
}

fn from_bundle_state(c: &mut Criterion) {
    let mut group = c.benchmark_group("from_bundle_state");
    for (accounts, slots) in [(500, 4), (5_000, 4), (1, 20_000)] {
        let state = bundle(accounts, slots);
        let id = format!("{accounts}x{slots}");
        group.throughput(Throughput::Elements((accounts * (slots + 1)) as u64));

        let expected = from_bundle_state_unbatched(state.iter().map(|(a, b)| (a, b)));
        group.bench_function(BenchmarkId::new("unbatched", &id), |b| {
            b.iter(|| from_bundle_state_unbatched(black_box(&state).iter().map(|(a, b)| (a, b))))
        });
        for backend in backends() {
            KeccakBackend::set_override(Some(backend));
            let hashed = HashedPostState::from_bundle_state::<KeccakKeyHasher>(
                state.iter().map(|(a, b)| (a, b)),
            );
            assert_eq!(hashed, expected);
            group.bench_function(BenchmarkId::new(backend_name(backend), &id), |b| {
                b.iter(|| {
                    HashedPostState::from_bundle_state::<KeccakKeyHasher>(
                        black_box(&state).iter().map(|(a, b)| (a, b)),
                    )
                })
            });
        }
        KeccakBackend::set_override(None);
    }
    group.finish();
}

/// One transaction's touched accounts and the storage slots it changed in each.
struct Tx {
    accounts: Vec<(Address, Vec<U256>)>,
}

fn address(tag: u8, n: u64) -> Address {
    let mut address = Address::repeat_byte(tag);
    address[12..].copy_from_slice(&n.to_be_bytes());
    address
}

fn slot(tag: u64, n: u64) -> U256 {
    U256::from(n) | (U256::from(tag) << 192)
}

/// A block of token transfers with realistic key reuse: every transaction touches two hot
/// contracts (a token and a fee contract, the same in every block) and its own sender; it changes
/// the sender's and the recipient's token balance (recipients come from a small popular set half
/// of the time), one hot fee slot, and the sender's fee balance. `salt` makes the per-block keys
/// fresh, as they are for a new block.
fn transfer_block(txs: u64, salt: u64) -> Vec<Tx> {
    let token = address(0xaa, 1);
    let fees = address(0xfe, 1);
    (0..txs)
        .map(|i| {
            let unique = salt * 1_000_000 + i;
            let sender = address(0x5e, unique);
            let recipient = if i % 2 == 0 { i % 64 } else { 1_000_000_000 + unique };
            Tx {
                accounts: vec![
                    (sender, vec![]),
                    (token, vec![slot(1, unique), slot(1, recipient)]),
                    (fees, vec![slot(2, 0), slot(3, unique)]),
                ],
            }
        })
        .collect()
}

/// Hashes each transaction's state update one key at a time, as the state-root task did before
/// keys were hashed in batches.
fn per_tx_unbatched(block: &[Tx]) -> usize {
    let mut n = 0;
    for tx in block {
        let mut state = HashedPostState::with_capacity(tx.accounts.len());
        for (address, slots) in &tx.accounts {
            let hashed_address = keccak256(address);
            state.accounts.insert(hashed_address, None);
            if !slots.is_empty() {
                let storage = HashedStorage::from_iter(
                    slots.iter().map(|slot| (keccak256(B256::from(*slot)), U256::ONE)),
                );
                state.storages.insert(hashed_address, storage);
            }
        }
        n += state.accounts.len();
    }
    n
}

/// [`per_tx_unbatched`] with keys hashed in batches.
fn per_tx_batched(block: &[Tx]) -> usize {
    let mut n = 0;
    for tx in block {
        let mut state = HashedPostState::with_capacity(tx.accounts.len());
        keccak256_batch_with(
            &tx.accounts,
            |(address, _)| *address,
            |(_, slots), hashed_address| {
                state.accounts.insert(hashed_address, None);
                if !slots.is_empty() {
                    let storage = HashedStorage::from_plain_storage(
                        slots.iter().map(|slot| (slot, &U256::ONE)),
                    );
                    state.storages.insert(hashed_address, storage);
                }
            },
        );
        n += state.accounts.len();
    }
    n
}

/// The block's changes as a bundle, for the hashing at the end of the block.
fn block_bundle(block: &[Tx]) -> Vec<(Address, BundleAccount)> {
    let mut accounts: alloy_primitives::map::AddressMap<StorageWithOriginalValues> =
        Default::default();
    for tx in block {
        for (address, slots) in &tx.accounts {
            let storage = accounts.entry(*address).or_default();
            for slot in slots {
                storage
                    .insert(*slot, StorageSlot { present_value: U256::ONE, ..Default::default() });
            }
        }
    }
    accounts
        .into_iter()
        .map(|(address, storage)| {
            let account = BundleAccount {
                status: AccountStatus::Changed,
                info: Some(AccountInfo::default()),
                storage,
                original_info: None,
            };
            (address, account)
        })
        .collect()
}

/// A block's state keys hashed twice, as in the engine: once per transaction for the state root
/// task, then for the whole block. With the global keccak cache enabled, the second pass and the
/// hot contracts mostly hit the cache when hashed one at a time.
fn state_keys_block(c: &mut Criterion) {
    const TXS: u64 = 400;
    let mut group = c.benchmark_group("state_keys_block");
    group.sample_size(30);
    let mut salt = 1u64;
    let mut fresh_block = || {
        salt += 1;
        let block = transfer_block(TXS, salt);
        let bundle = block_bundle(&block);
        (block, bundle)
    };

    for (name, backend) in core::iter::once(("unbatched", None))
        .chain(backends().map(|backend| (backend_name(backend), Some(backend))))
    {
        if let Some(backend) = backend {
            KeccakBackend::set_override(Some(backend));
        }
        for phase in ["per_tx", "block_end", "both"] {
            group.bench_function(BenchmarkId::new(name, phase), |b| {
                b.iter_custom(|iters| {
                    let mut total = std::time::Duration::ZERO;
                    for _ in 0..iters {
                        let (block, bundle) = fresh_block();
                        let start = std::time::Instant::now();
                        if phase != "block_end" {
                            black_box(match backend {
                                None => per_tx_unbatched(&block),
                                Some(_) => per_tx_batched(&block),
                            });
                        }
                        if phase != "per_tx" {
                            let state = bundle.iter().map(|(a, b)| (a, b));
                            black_box(match backend {
                                None => from_bundle_state_unbatched(state),
                                Some(_) => {
                                    HashedPostState::from_bundle_state::<KeccakKeyHasher>(state)
                                }
                            });
                        }
                        total += start.elapsed();
                    }
                    total
                })
            });
        }
    }
    KeccakBackend::set_override(None);
    group.finish();
}

criterion_group!(benches, throughput, small_batches, from_bundle_state, state_keys_block);
criterion_main!(benches);
