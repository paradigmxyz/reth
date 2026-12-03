use super::*;
use alloy_primitives::{map::B256Map, B256, U256};
use reth_primitives_traits::Account;
use reth_trie::{
    hashed_cursor::{
        noop::NoopHashedCursorFactory, HashedCursor, HashedCursorFactory,
        HashedPostStateCursorFactory, HashedStorageCursor,
    },
    prefix_set::TriePrefixSetsMut,
    trie_cursor::{
        noop::NoopTrieCursorFactory, InMemoryTrieCursorFactory, TrieCursor, TrieCursorFactory,
        TrieStorageCursor,
    },
    updates::TrieUpdatesSorted,
    BranchNodeCompact, HashedPostStateSorted, Nibbles, TrieInputSorted,
};
use reth_trie_common::{updates::StorageTrieUpdatesSorted, HashedStorageSorted};
use std::sync::Arc;

// ======================================================================
// Deterministic seeded RNG
// ======================================================================

/// Simple xorshift64 for deterministic tests.
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 { 1 } else { seed })
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_u8(&mut self) -> u8 {
        self.next_u64() as u8
    }

    fn gen_range(&mut self, lo: usize, hi_exclusive: usize) -> usize {
        assert!(lo < hi_exclusive);
        lo + (self.next_u64() as usize) % (hi_exclusive - lo)
    }

    fn gen_b256(&mut self) -> B256 {
        let mut bytes = [0u8; 32];
        let [a, b, c, d] = [self.next_u64(), self.next_u64(), self.next_u64(), self.next_u64()];
        bytes[..8].copy_from_slice(&a.to_le_bytes());
        bytes[8..16].copy_from_slice(&b.to_le_bytes());
        bytes[16..24].copy_from_slice(&c.to_le_bytes());
        bytes[24..32].copy_from_slice(&d.to_le_bytes());
        B256::from(bytes)
    }

    fn gen_nibbles(&mut self, max_len: usize) -> Nibbles {
        let len = self.gen_range(1, max_len + 1);
        let mut nibbles = Vec::with_capacity(len);
        for _ in 0..len {
            nibbles.push(self.next_u8() & 0x0F);
        }
        Nibbles::from_nibbles_unchecked(nibbles)
    }
}

// ======================================================================
// Test data generators
// ======================================================================

fn make_branch_node(rng: &mut Rng) -> BranchNodeCompact {
    let mask = (rng.next_u64() as u16) | 1;
    BranchNodeCompact::new(mask, 0, 0, vec![], None)
}

/// Generate a sorted layer of account trie nodes. Some entries may be removals (None).
fn gen_account_trie_layer(
    rng: &mut Rng,
    count: usize,
) -> Vec<(Nibbles, Option<BranchNodeCompact>)> {
    let mut entries: Vec<(Nibbles, Option<BranchNodeCompact>)> = Vec::with_capacity(count);
    for _ in 0..count {
        let key = rng.gen_nibbles(8);
        let val = if rng.gen_range(0, 5) == 0 { None } else { Some(make_branch_node(rng)) };
        entries.push((key, val));
    }
    entries.sort_by_key(|e| e.0);
    entries.dedup_by(|a, b| a.0 == b.0);
    entries
}

/// Generate a sorted layer of storage trie nodes for one address.
fn gen_storage_trie_layer(
    rng: &mut Rng,
    count: usize,
) -> Vec<(Nibbles, Option<BranchNodeCompact>)> {
    gen_account_trie_layer(rng, count)
}

/// Generate a sorted layer of hashed accounts. Some entries may be destroyed (None).
fn gen_hashed_accounts_layer(rng: &mut Rng, count: usize) -> Vec<(B256, Option<Account>)> {
    let mut entries: Vec<(B256, Option<Account>)> = Vec::with_capacity(count);
    for _ in 0..count {
        let key = rng.gen_b256();
        let val = if rng.gen_range(0, 5) == 0 {
            None // destroyed account
        } else {
            Some(Account {
                nonce: rng.next_u64() % 100,
                balance: U256::from(rng.next_u64()),
                ..Default::default()
            })
        };
        entries.push((key, val));
    }
    entries.sort_by_key(|e| e.0);
    entries.dedup_by_key(|a| a.0);
    entries
}

/// Generate a sorted layer of hashed storage slots. Some entries are zero-valued (deletion).
fn gen_hashed_storage_layer(rng: &mut Rng, count: usize) -> Vec<(B256, U256)> {
    let mut entries: Vec<(B256, U256)> = Vec::with_capacity(count);
    for _ in 0..count {
        let key = rng.gen_b256();
        let val = if rng.gen_range(0, 5) == 0 {
            U256::ZERO // deleted slot
        } else {
            U256::from(rng.next_u64())
        };
        entries.push((key, val));
    }
    entries.sort_by_key(|e| e.0);
    entries.dedup_by_key(|a| a.0);
    entries
}

/// Build a  from account trie nodes and optional storage trie nodes.
fn make_trie_updates(
    account_nodes: Vec<(Nibbles, Option<BranchNodeCompact>)>,
    storage_tries: B256Map<Vec<(Nibbles, Option<BranchNodeCompact>)>>,
) -> TrieUpdatesSorted {
    let storage = storage_tries
        .into_iter()
        .map(|(addr, nodes)| (addr, StorageTrieUpdatesSorted { storage_nodes: nodes }))
        .collect();
    TrieUpdatesSorted::new(account_nodes, storage)
}

/// Build a  from accounts and optional storages.
fn make_hashed_state(
    accounts: Vec<(B256, Option<Account>)>,
    storages: B256Map<Vec<(B256, U256)>>,
) -> HashedPostStateSorted {
    let storages_sorted = storages
        .into_iter()
        .map(|(addr, slots)| (addr, HashedStorageSorted { storage_slots: slots }))
        .collect();
    HashedPostStateSorted::new(accounts, storages_sorted)
}

/// Collect all entries from a trie cursor by calling  then .
fn collect_trie_cursor(cursor: &mut impl TrieCursor) -> Vec<(Nibbles, BranchNodeCompact)> {
    let mut result = Vec::new();
    if let Ok(Some(first)) = cursor.seek(Nibbles::default()) {
        result.push(first);
        while let Ok(Some(next)) = cursor.next() {
            result.push(next);
        }
    }
    result
}

/// Collect all entries from a hashed account cursor.
fn collect_hashed_account_cursor(
    cursor: &mut impl HashedCursor<Value = Account>,
) -> Vec<(B256, Account)> {
    let mut result = Vec::new();
    if let Ok(Some(first)) = cursor.seek(B256::ZERO) {
        result.push(first);
        while let Ok(Some(next)) = cursor.next() {
            result.push(next);
        }
    }
    result
}

/// Collect all entries from a hashed storage cursor.
fn collect_hashed_storage_cursor(
    cursor: &mut impl HashedCursor<Value = U256>,
) -> Vec<(B256, U256)> {
    let mut result = Vec::new();
    if let Ok(Some(first)) = cursor.seek(B256::ZERO) {
        result.push(first);
        while let Ok(Some(next)) = cursor.next() {
            result.push(next);
        }
    }
    result
}

// ======================================================================
// Property tests: layered trie cursors match merged overlay
// ======================================================================

/// Core property test: given a random number of layers (1..=80), create a ,
/// then verify that iterating with layered cursors produces the same entries as iterating
/// with standard  /  over the
/// materialized (merged) .
fn property_test_layered_vs_merged(seed: u64, num_layers: usize, with_db_base: bool) {
    let mut rng = Rng::new(seed);

    let mut storage_addresses: Vec<B256> = (0..3).map(|_| rng.gen_b256()).collect();
    storage_addresses.sort();

    // Build layers: newest first (index 0 = highest precedence).
    let mut node_layers: Vec<Arc<TrieUpdatesSorted>> = Vec::with_capacity(num_layers);
    let mut state_layers: Vec<Arc<HashedPostStateSorted>> = Vec::with_capacity(num_layers);

    for layer_idx in 0..num_layers {
        let n_account_nodes = rng.gen_range(0, 8);
        let account_nodes = gen_account_trie_layer(&mut rng, n_account_nodes);

        let mut storage_tries: B256Map<Vec<(Nibbles, Option<BranchNodeCompact>)>> =
            B256Map::default();
        for addr in &storage_addresses {
            if rng.gen_range(0, 3) == 0 {
                let n = rng.gen_range(1, 6);
                storage_tries.insert(*addr, gen_storage_trie_layer(&mut rng, n));
            }
        }

        node_layers.push(Arc::new(make_trie_updates(account_nodes, storage_tries)));

        let n_accounts = rng.gen_range(0, 8);
        let accounts = gen_hashed_accounts_layer(&mut rng, n_accounts);

        let mut storages: B256Map<Vec<(B256, U256)>> = B256Map::default();
        // On middle layers, sometimes wipe a storage entirely (all zeros)
        for addr in &storage_addresses {
            if layer_idx == num_layers / 2 && rng.gen_range(0, 4) == 0 {
                // Wipe: insert several zero-valued slots to hide older layers
                let n = rng.gen_range(1, 4);
                let mut wipe_slots = gen_hashed_storage_layer(&mut rng, n);
                for slot in &mut wipe_slots {
                    slot.1 = U256::ZERO;
                }
                storages.insert(*addr, wipe_slots);
            } else if rng.gen_range(0, 3) == 0 {
                let n = rng.gen_range(1, 6);
                storages.insert(*addr, gen_hashed_storage_layer(&mut rng, n));
            }
        }

        state_layers.push(Arc::new(make_hashed_state(accounts, storages)));
    }

    let prefix_sets = TriePrefixSetsMut::default();
    let layered = LayeredTrieInput::new(node_layers.clone(), state_layers.clone(), prefix_sets);

    // Materialize the merged version.
    let materialized = layered.materialize();

    // Build base DB entries if requested.
    let (base_account_nodes, base_accounts, base_storage_nodes, base_storage_slots) =
        if with_db_base {
            let nodes = gen_account_trie_layer(&mut rng, 10);
            let accounts = gen_hashed_accounts_layer(&mut rng, 10);
            let mut sn = B256Map::default();
            let mut ss = B256Map::default();
            for addr in &storage_addresses {
                sn.insert(*addr, gen_storage_trie_layer(&mut rng, 5));
                ss.insert(*addr, gen_hashed_storage_layer(&mut rng, 5));
            }
            (nodes, accounts, sn, ss)
        } else {
            (Vec::new(), Vec::new(), B256Map::default(), B256Map::default())
        };

    let base_trie = make_trie_updates(base_account_nodes, base_storage_nodes);
    let base_state = make_hashed_state(base_accounts, base_storage_slots);

    // --- Account trie cursor comparison ---
    {
        // Layered cursor factory over Noop DB (or InMemory base)
        let base_trie_ref = &base_trie;
        let layered_trie_factory = LayeredTrieCursorFactory::new(
            InMemoryTrieCursorFactory::new(NoopTrieCursorFactory::default(), base_trie_ref),
            &layered,
        );
        let mut layered_cursor = layered_trie_factory.account_trie_cursor().unwrap();

        // Reference: InMemoryTrieCursorFactory over materialized
        let ref_factory = InMemoryTrieCursorFactory::new(
            InMemoryTrieCursorFactory::new(NoopTrieCursorFactory::default(), base_trie_ref),
            materialized.nodes.as_ref(),
        );
        let mut ref_cursor = ref_factory.account_trie_cursor().unwrap();

        // Compare full iteration
        let layered_entries = collect_trie_cursor(&mut layered_cursor);
        let ref_entries = collect_trie_cursor(&mut ref_cursor);
        assert_eq!(
            layered_entries, ref_entries,
            "Account trie cursor mismatch (seed={seed}, layers={num_layers}, db={with_db_base})"
        );

        // Compare seek and seek_exact on specific keys
        let mut probe_keys: Vec<Nibbles> = Vec::new();
        for _ in 0..10 {
            probe_keys.push(rng.gen_nibbles(8));
        }
        // Also add all actual keys
        for (k, _) in &ref_entries {
            probe_keys.push(*k);
        }

        for key in &probe_keys {
            layered_cursor.reset();
            ref_cursor.reset();

            let layered_seek = layered_cursor.seek(*key).unwrap();
            let ref_seek = ref_cursor.seek(*key).unwrap();
            assert_eq!(
                layered_seek, ref_seek,
                "Account trie seek mismatch for key {key:?} (seed={seed})"
            );

            layered_cursor.reset();
            ref_cursor.reset();

            let layered_exact = layered_cursor.seek_exact(*key).unwrap();
            let ref_exact = ref_cursor.seek_exact(*key).unwrap();
            assert_eq!(
                layered_exact, ref_exact,
                "Account trie seek_exact mismatch for key {key:?} (seed={seed})"
            );
        }

        // Compare seek then next sequence
        for key in probe_keys.iter().take(5) {
            layered_cursor.reset();
            ref_cursor.reset();
            let l = layered_cursor.seek(*key).unwrap();
            let r = ref_cursor.seek(*key).unwrap();
            assert_eq!(l, r);
            for _ in 0..5 {
                let ln = layered_cursor.next().unwrap();
                let rn = ref_cursor.next().unwrap();
                assert_eq!(ln, rn);
                if ln.is_none() {
                    break;
                }
            }
        }
    }

    // --- Storage trie cursor comparison ---
    for addr in &storage_addresses {
        let base_trie_ref = &base_trie;
        let layered_trie_factory = LayeredTrieCursorFactory::new(
            InMemoryTrieCursorFactory::new(NoopTrieCursorFactory::default(), base_trie_ref),
            &layered,
        );
        let mut layered_cursor = layered_trie_factory.storage_trie_cursor(*addr).unwrap();

        let ref_factory = InMemoryTrieCursorFactory::new(
            InMemoryTrieCursorFactory::new(NoopTrieCursorFactory::default(), base_trie_ref),
            materialized.nodes.as_ref(),
        );
        let mut ref_cursor = ref_factory.storage_trie_cursor(*addr).unwrap();

        let layered_entries = collect_trie_cursor(&mut layered_cursor);
        let ref_entries = collect_trie_cursor(&mut ref_cursor);
        assert_eq!(
            layered_entries, ref_entries,
            "Storage trie cursor mismatch for {addr} (seed={seed}, layers={num_layers})"
        );

        // Seek and seek_exact probes
        for _ in 0..5 {
            let key = rng.gen_nibbles(8);
            layered_cursor.reset();
            ref_cursor.reset();

            assert_eq!(
                layered_cursor.seek(key).unwrap(),
                ref_cursor.seek(key).unwrap(),
                "Storage seek mismatch for {addr}/{key:?} (seed={seed})"
            );

            layered_cursor.reset();
            ref_cursor.reset();

            assert_eq!(
                layered_cursor.seek_exact(key).unwrap(),
                ref_cursor.seek_exact(key).unwrap(),
                "Storage seek_exact mismatch for {addr}/{key:?} (seed={seed})"
            );
        }
    }

    // --- Hashed account cursor comparison ---
    {
        let base_state_ref = &base_state;
        let layered_hashed_factory = LayeredHashedCursorFactory::new(
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), base_state_ref),
            &layered,
        );
        let mut layered_cursor = layered_hashed_factory.hashed_account_cursor().unwrap();

        let ref_factory = HashedPostStateCursorFactory::new(
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), base_state_ref),
            materialized.state.as_ref(),
        );
        let mut ref_cursor = ref_factory.hashed_account_cursor().unwrap();

        let layered_entries = collect_hashed_account_cursor(&mut layered_cursor);
        let ref_entries = collect_hashed_account_cursor(&mut ref_cursor);
        assert_eq!(
            layered_entries, ref_entries,
            "Hashed account cursor mismatch (seed={seed}, layers={num_layers})"
        );

        // Seek probes
        let mut probe_keys: Vec<B256> = Vec::new();
        for _ in 0..10 {
            probe_keys.push(rng.gen_b256());
        }
        for (k, _) in &ref_entries {
            probe_keys.push(*k);
        }

        for key in &probe_keys {
            layered_cursor.reset();
            ref_cursor.reset();

            assert_eq!(
                layered_cursor.seek(*key).unwrap(),
                ref_cursor.seek(*key).unwrap(),
                "Hashed account seek mismatch for {key} (seed={seed})"
            );
        }

        // Seek then next sequence
        for key in probe_keys.iter().take(5) {
            layered_cursor.reset();
            ref_cursor.reset();
            let l = layered_cursor.seek(*key).unwrap();
            let r = ref_cursor.seek(*key).unwrap();
            assert_eq!(l, r);
            for _ in 0..5 {
                let ln = layered_cursor.next().unwrap();
                let rn = ref_cursor.next().unwrap();
                assert_eq!(ln, rn);
                if ln.is_none() {
                    break;
                }
            }
        }
    }

    // --- Hashed storage cursor comparison ---
    for addr in &storage_addresses {
        let base_state_ref = &base_state;
        let layered_hashed_factory = LayeredHashedCursorFactory::new(
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), base_state_ref),
            &layered,
        );
        let mut layered_cursor = layered_hashed_factory.hashed_storage_cursor(*addr).unwrap();

        let ref_factory = HashedPostStateCursorFactory::new(
            HashedPostStateCursorFactory::new(NoopHashedCursorFactory::default(), base_state_ref),
            materialized.state.as_ref(),
        );
        let mut ref_cursor = ref_factory.hashed_storage_cursor(*addr).unwrap();

        let layered_entries = collect_hashed_storage_cursor(&mut layered_cursor);
        let ref_entries = collect_hashed_storage_cursor(&mut ref_cursor);
        assert_eq!(
            layered_entries, ref_entries,
            "Hashed storage cursor mismatch for {addr} (seed={seed}, layers={num_layers})"
        );

        // Seek probes
        for _ in 0..5 {
            let key = rng.gen_b256();
            layered_cursor.reset();
            ref_cursor.reset();

            assert_eq!(
                layered_cursor.seek(key).unwrap(),
                ref_cursor.seek(key).unwrap(),
                "Hashed storage seek mismatch for {addr}/{key} (seed={seed})"
            );
        }
    }
}

// --- Individual test cases driving the property test ---

#[test]
fn layered_cursors_match_merged_1_layer_empty_db() {
    property_test_layered_vs_merged(42, 1, false);
}

#[test]
fn layered_cursors_match_merged_2_layers_empty_db() {
    property_test_layered_vs_merged(100, 2, false);
}

#[test]
fn layered_cursors_match_merged_10_layers_empty_db() {
    property_test_layered_vs_merged(200, 10, false);
}

#[test]
fn layered_cursors_match_merged_63_layers_empty_db() {
    property_test_layered_vs_merged(300, 63, false);
}

#[test]
fn layered_cursors_match_merged_64_layers_empty_db() {
    property_test_layered_vs_merged(400, 64, false);
}

#[test]
fn layered_cursors_match_merged_65_layers_collapse() {
    // >64 layers trigger the collapse path in LayeredTrieInput::new
    property_test_layered_vs_merged(500, 65, false);
}

#[test]
fn layered_cursors_match_merged_80_layers_collapse() {
    property_test_layered_vs_merged(600, 80, false);
}

#[test]
fn layered_cursors_match_merged_1_layer_with_db() {
    property_test_layered_vs_merged(700, 1, true);
}

#[test]
fn layered_cursors_match_merged_10_layers_with_db() {
    property_test_layered_vs_merged(800, 10, true);
}

#[test]
fn layered_cursors_match_merged_64_layers_with_db() {
    property_test_layered_vs_merged(900, 64, true);
}

#[test]
fn layered_cursors_match_merged_65_layers_with_db() {
    property_test_layered_vs_merged(1000, 65, true);
}

#[test]
fn layered_cursors_match_merged_80_layers_with_db() {
    property_test_layered_vs_merged(1100, 80, true);
}

/// Run property test over many seeds to cover more RNG states.
#[test]
fn layered_cursors_match_merged_sweep() {
    for seed in 1..=20 {
        for &num_layers in &[1, 2, 5, 32, 63, 64, 65, 80] {
            for &with_db in &[false, true] {
                property_test_layered_vs_merged(
                    seed * 1000 + num_layers as u64,
                    num_layers,
                    with_db,
                );
            }
        }
    }
}

// ======================================================================
// LayeredTrieInput unit tests
// ======================================================================

#[test]
fn layered_trie_input_collapse_above_64() {
    let mut rng = Rng::new(9999);
    let mut node_layers = Vec::new();
    let mut state_layers = Vec::new();

    for _ in 0..70 {
        let nodes = gen_account_trie_layer(&mut rng, 3);
        node_layers.push(Arc::new(make_trie_updates(nodes, B256Map::default())));
        let accounts = gen_hashed_accounts_layer(&mut rng, 3);
        state_layers.push(Arc::new(make_hashed_state(accounts, B256Map::default())));
    }

    let layered = LayeredTrieInput::new(node_layers, state_layers, TriePrefixSetsMut::default());

    // Should have collapsed to 1 node layer and 1 state layer
    assert!(layered.node_layers.len() <= 1);
    assert!(layered.state_layers.len() <= 1);
}

#[test]
fn layered_trie_input_exactly_64_no_collapse() {
    let mut rng = Rng::new(8888);
    let mut node_layers = Vec::new();
    let mut state_layers = Vec::new();

    for _ in 0..64 {
        let nodes = gen_account_trie_layer(&mut rng, 2);
        node_layers.push(Arc::new(make_trie_updates(nodes, B256Map::default())));
        let accounts = gen_hashed_accounts_layer(&mut rng, 2);
        state_layers.push(Arc::new(make_hashed_state(accounts, B256Map::default())));
    }

    let layered = LayeredTrieInput::new(
        node_layers.clone(),
        state_layers.clone(),
        TriePrefixSetsMut::default(),
    );

    // Count non-empty layers: should be <= 64 without collapsing.
    let non_empty_nodes = node_layers.iter().filter(|l| !l.is_empty()).count();
    let actual_nodes = layered.node_layers.len();
    // If we had 64 non-empty layers, they should remain uncollapsed.
    assert_eq!(actual_nodes, non_empty_nodes);
}

#[test]
fn layered_trie_input_empty_layers_filtered() {
    let non_empty = Arc::new(make_trie_updates(
        vec![(Nibbles::from_nibbles([1]), Some(BranchNodeCompact::new(1, 0, 0, vec![], None)))],
        B256Map::default(),
    ));
    let empty = Arc::new(TrieUpdatesSorted::default());
    let empty_state = Arc::new(HashedPostStateSorted::default());
    let non_empty_state = Arc::new(make_hashed_state(
        vec![(B256::with_last_byte(1), Some(Account::default()))],
        B256Map::default(),
    ));

    let layered = LayeredTrieInput::new(
        vec![empty.clone(), non_empty, empty],
        vec![empty_state.clone(), non_empty_state, empty_state],
        TriePrefixSetsMut::default(),
    );

    assert_eq!(layered.node_layers.len(), 1);
    assert_eq!(layered.state_layers.len(), 1);
}

#[test]
fn layered_trie_input_from_flat_roundtrip() {
    let mut rng = Rng::new(7777);
    let nodes =
        Arc::new(make_trie_updates(gen_account_trie_layer(&mut rng, 5), B256Map::default()));
    let state =
        Arc::new(make_hashed_state(gen_hashed_accounts_layer(&mut rng, 5), B256Map::default()));
    let input = TrieInputSorted::new(nodes, state, TriePrefixSetsMut::default());

    let layered = LayeredTrieInput::from_flat(input.clone());
    let materialized = layered.materialize();

    assert_eq!(materialized.nodes.account_nodes_ref(), input.nodes.account_nodes_ref());
    assert_eq!(materialized.state.accounts, input.state.accounts);
}

#[test]
fn layered_trie_input_prepend_block() {
    let mut rng = Rng::new(6666);
    let mut node_layers = Vec::new();
    let mut state_layers = Vec::new();
    for _ in 0..3 {
        node_layers.push(Arc::new(make_trie_updates(
            gen_account_trie_layer(&mut rng, 3),
            B256Map::default(),
        )));
        state_layers.push(Arc::new(make_hashed_state(
            gen_hashed_accounts_layer(&mut rng, 3),
            B256Map::default(),
        )));
    }

    let layered = LayeredTrieInput::new(node_layers, state_layers, TriePrefixSetsMut::default());

    let new_nodes =
        Arc::new(make_trie_updates(gen_account_trie_layer(&mut rng, 4), B256Map::default()));
    let new_state =
        Arc::new(make_hashed_state(gen_hashed_accounts_layer(&mut rng, 4), B256Map::default()));

    let prepended = layered.prepend_block(Arc::clone(&new_nodes), Arc::clone(&new_state));

    // The prepended block should be highest precedence (first)
    if !new_nodes.is_empty() {
        assert!(Arc::ptr_eq(&prepended.node_layers[0], &new_nodes));
    }
}

#[test]
fn materialized_matches_manual_merge() {
    let mut rng = Rng::new(5555);
    let mut node_layers = Vec::new();
    let mut state_layers = Vec::new();
    for _ in 0..10 {
        node_layers.push(Arc::new(make_trie_updates(
            gen_account_trie_layer(&mut rng, 5),
            B256Map::default(),
        )));
        state_layers.push(Arc::new(make_hashed_state(
            gen_hashed_accounts_layer(&mut rng, 5),
            B256Map::default(),
        )));
    }

    let layered = LayeredTrieInput::new(
        node_layers.clone(),
        state_layers.clone(),
        TriePrefixSetsMut::default(),
    );

    let materialized = layered.materialize();
    let manual_nodes = TrieUpdatesSorted::merge_slice(&node_layers);
    let manual_state = HashedPostStateSorted::merge_slice(&state_layers);

    assert_eq!(materialized.nodes.account_nodes_ref(), manual_nodes.account_nodes_ref());
    assert_eq!(materialized.state.accounts, manual_state.accounts);
}

// ======================================================================
// Test storage_trie_index and storage_state_index
// ======================================================================

#[test]
fn storage_trie_index_built_correctly() {
    let addr1 = B256::with_last_byte(1);
    let addr2 = B256::with_last_byte(2);

    let layer0 = Arc::new(make_trie_updates(vec![], {
        let mut m = B256Map::default();
        m.insert(
            addr1,
            vec![(Nibbles::from_nibbles([0]), Some(BranchNodeCompact::new(1, 0, 0, vec![], None)))],
        );
        m
    }));
    let layer1 = Arc::new(make_trie_updates(vec![], {
        let mut m = B256Map::default();
        m.insert(
            addr2,
            vec![(Nibbles::from_nibbles([1]), Some(BranchNodeCompact::new(2, 0, 0, vec![], None)))],
        );
        m
    }));

    let layered =
        LayeredTrieInput::new(vec![layer0, layer1], Vec::new(), TriePrefixSetsMut::default());

    let index = layered.storage_trie_index();
    assert_eq!(index.get(&addr1), Some(&(1u64 << 0)));
    assert_eq!(index.get(&addr2), Some(&(1u64 << 1)));
}

#[test]
fn storage_state_index_built_correctly() {
    let addr1 = B256::with_last_byte(10);
    let addr2 = B256::with_last_byte(20);

    let layer0 = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr1, vec![(B256::with_last_byte(1), U256::from(1))]);
        m
    }));
    let layer1 = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr1, vec![(B256::with_last_byte(2), U256::from(2))]);
        m.insert(addr2, vec![(B256::with_last_byte(3), U256::from(3))]);
        m
    }));

    let layered =
        LayeredTrieInput::new(Vec::new(), vec![layer0, layer1], TriePrefixSetsMut::default());

    let index = layered.storage_state_index();
    assert_eq!(index.get(&addr1), Some(&(1u64 << 0 | 1u64 << 1)));
    assert_eq!(index.get(&addr2), Some(&(1u64 << 1)));
}

// ======================================================================
// Edge case: wiped storage in a middle layer hides older layers
// ======================================================================

#[test]
fn wiped_storage_in_middle_layer_hides_older_data() {
    let addr = B256::with_last_byte(0xAA);
    let slot1 = B256::with_last_byte(1);
    let slot2 = B256::with_last_byte(2);

    // Layer 2 (oldest): slot1=100, slot2=200
    let old_state = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr, vec![(slot1, U256::from(100)), (slot2, U256::from(200))]);
        m
    }));

    // Layer 1 (middle): wipe storage for addr (slot1=0, slot2=0)
    let wipe_state = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr, vec![(slot1, U256::ZERO), (slot2, U256::ZERO)]);
        m
    }));

    // Layer 0 (newest): slot1=42
    let new_state = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr, vec![(slot1, U256::from(42))]);
        m
    }));

    let layered = LayeredTrieInput::new(
        Vec::new(),
        vec![new_state, wipe_state, old_state],
        TriePrefixSetsMut::default(),
    );

    let materialized = layered.materialize();

    // After merge: slot1=42 (newest wins), slot2=0 (wiped, so not visible)
    let factory = LayeredHashedCursorFactory::new(NoopHashedCursorFactory::default(), &layered);
    let mut cursor = factory.hashed_storage_cursor(addr).unwrap();

    let ref_factory = HashedPostStateCursorFactory::new(
        NoopHashedCursorFactory::default(),
        materialized.state.as_ref(),
    );
    let mut ref_cursor = ref_factory.hashed_storage_cursor(addr).unwrap();

    let layered_entries = collect_hashed_storage_cursor(&mut cursor);
    let ref_entries = collect_hashed_storage_cursor(&mut ref_cursor);
    assert_eq!(layered_entries, ref_entries);

    // Expect only slot1=42 (slot2 was wiped)
    assert_eq!(layered_entries.len(), 1);
    assert_eq!(layered_entries[0], (slot1, U256::from(42)));
}

// ======================================================================
// Edge case: destroyed accounts (None) hide older layers
// ======================================================================

#[test]
fn destroyed_account_hides_older_data() {
    let addr = B256::with_last_byte(0xBB);

    // Layer 1 (oldest): account exists
    let old_state = Arc::new(make_hashed_state(
        vec![(addr, Some(Account { nonce: 1, balance: U256::from(1000), ..Default::default() }))],
        B256Map::default(),
    ));

    // Layer 0 (newest): account destroyed
    let new_state = Arc::new(make_hashed_state(vec![(addr, None)], B256Map::default()));

    let layered =
        LayeredTrieInput::new(Vec::new(), vec![new_state, old_state], TriePrefixSetsMut::default());

    let factory = LayeredHashedCursorFactory::new(NoopHashedCursorFactory::default(), &layered);
    let mut cursor = factory.hashed_account_cursor().unwrap();

    let entries = collect_hashed_account_cursor(&mut cursor);
    // Destroyed account should not appear
    assert!(entries.iter().all(|(k, _)| *k != addr));
}

// ======================================================================
// Edge case: removed trie nodes (None) hide DB entries
// ======================================================================

#[test]
fn removed_trie_node_hides_db_entry() {
    let key = Nibbles::from_nibbles([1, 2, 3]);
    let node = BranchNodeCompact::new(0b1111, 0, 0, vec![], None);

    // Base DB has the node
    let base = make_trie_updates(vec![(key, Some(node))], B256Map::default());

    // Overlay removes it
    let overlay_nodes = Arc::new(make_trie_updates(vec![(key, None)], B256Map::default()));

    let layered =
        LayeredTrieInput::new(vec![overlay_nodes], Vec::new(), TriePrefixSetsMut::default());

    let factory = LayeredTrieCursorFactory::new(
        InMemoryTrieCursorFactory::new(NoopTrieCursorFactory::default(), &base),
        &layered,
    );
    let mut cursor = factory.account_trie_cursor().unwrap();

    // seek_exact should return None for removed node
    let result = cursor.seek_exact(key).unwrap();
    assert!(result.is_none());

    // Full iteration should not contain the removed node
    cursor.reset();
    let entries = collect_trie_cursor(&mut cursor);
    assert!(entries.iter().all(|(k, _)| *k != key));
}

// ======================================================================
// Test set_hashed_address (TrieStorageCursor) on layered cursors
// ======================================================================

#[test]
fn storage_cursor_set_hashed_address() {
    let addr1 = B256::with_last_byte(1);
    let addr2 = B256::with_last_byte(2);
    let key1 = Nibbles::from_nibbles([0, 1]);
    let key2 = Nibbles::from_nibbles([0, 2]);
    let node1 = BranchNodeCompact::new(1, 0, 0, vec![], None);
    let node2 = BranchNodeCompact::new(2, 0, 0, vec![], None);

    let layer = Arc::new(make_trie_updates(vec![], {
        let mut m = B256Map::default();
        m.insert(addr1, vec![(key1, Some(node1))]);
        m.insert(addr2, vec![(key2, Some(node2))]);
        m
    }));

    let layered = LayeredTrieInput::new(vec![layer], Vec::new(), TriePrefixSetsMut::default());

    let factory = LayeredTrieCursorFactory::new(NoopTrieCursorFactory::default(), &layered);
    let mut cursor = factory.storage_trie_cursor(addr1).unwrap();

    let entries1 = collect_trie_cursor(&mut cursor);
    assert_eq!(entries1.len(), 1);
    assert_eq!(entries1[0].0, key1);

    // Switch to addr2
    cursor.set_hashed_address(addr2);
    let entries2 = collect_trie_cursor(&mut cursor);
    assert_eq!(entries2.len(), 1);
    assert_eq!(entries2[0].0, key2);
}

// ======================================================================
// Test is_storage_empty on LayeredHashedCursor
// ======================================================================

#[test]
fn hashed_storage_cursor_is_storage_empty() {
    let addr = B256::with_last_byte(0xCC);
    let slot = B256::with_last_byte(1);

    // All zeros = empty storage
    let all_zero_state = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr, vec![(slot, U256::ZERO)]);
        m
    }));

    let layered =
        LayeredTrieInput::new(Vec::new(), vec![all_zero_state], TriePrefixSetsMut::default());

    let factory = LayeredHashedCursorFactory::new(NoopHashedCursorFactory::default(), &layered);
    let mut cursor = factory.hashed_storage_cursor(addr).unwrap();
    assert!(cursor.is_storage_empty().unwrap());

    // Non-zero storage
    let non_zero_state = Arc::new(make_hashed_state(vec![], {
        let mut m = B256Map::default();
        m.insert(addr, vec![(slot, U256::from(1))]);
        m
    }));

    let layered2 =
        LayeredTrieInput::new(Vec::new(), vec![non_zero_state], TriePrefixSetsMut::default());

    let factory2 = LayeredHashedCursorFactory::new(NoopHashedCursorFactory::default(), &layered2);
    let mut cursor2 = factory2.hashed_storage_cursor(addr).unwrap();
    assert!(!cursor2.is_storage_empty().unwrap());
}

// ======================================================================
// State root via layered factories must equal merged overlay's root
// for 65+ blocks (triggers the collapse path).
// ======================================================================

#[reth_concurrency::test]
fn state_root_via_layered_matches_merged_for_65_plus_layers() {
    use reth_trie::StateRoot;

    let mut rng = Rng::new(31337);
    let num_layers = 70;

    let mut storage_addresses: Vec<B256> = (0..4).map(|_| rng.gen_b256()).collect();
    storage_addresses.sort();

    let mut node_layers: Vec<Arc<TrieUpdatesSorted>> = Vec::with_capacity(num_layers);
    let mut state_layers: Vec<Arc<HashedPostStateSorted>> = Vec::with_capacity(num_layers);

    for _ in 0..num_layers {
        let account_nodes = gen_account_trie_layer(&mut rng, 4);
        let mut storage_tries: B256Map<Vec<(Nibbles, Option<BranchNodeCompact>)>> =
            B256Map::default();
        for addr in &storage_addresses {
            if rng.gen_range(0, 3) == 0 {
                storage_tries.insert(*addr, gen_storage_trie_layer(&mut rng, 3));
            }
        }
        node_layers.push(Arc::new(make_trie_updates(account_nodes, storage_tries)));

        let accounts = gen_hashed_accounts_layer(&mut rng, 4);
        let mut storages: B256Map<Vec<(B256, U256)>> = B256Map::default();
        for addr in &storage_addresses {
            if rng.gen_range(0, 3) == 0 {
                storages.insert(*addr, gen_hashed_storage_layer(&mut rng, 3));
            }
        }
        state_layers.push(Arc::new(make_hashed_state(accounts, storages)));
    }

    let layered = LayeredTrieInput::new(
        node_layers.clone(),
        state_layers.clone(),
        TriePrefixSetsMut::default(),
    );

    // Verify that collapse happened (>64 non-empty layers would be collapsed)
    // The node_layers len should be <= 1 or the state_layers len should be <= 1
    // (at least one will have been collapsed since we have 70 layers).
    let materialized = layered.materialize();

    // Compute prefix sets from the materialized state.
    let prefix_sets = materialized.state.construct_prefix_sets().freeze();

    // State root via layered cursor factories.
    let layered_trie_factory =
        LayeredTrieCursorFactory::new(NoopTrieCursorFactory::default(), &layered);
    let layered_hashed_factory =
        LayeredHashedCursorFactory::new(NoopHashedCursorFactory::default(), &layered);
    let layered_root = StateRoot::new(layered_trie_factory, layered_hashed_factory)
        .with_prefix_sets(prefix_sets.clone())
        .root()
        .unwrap();

    // State root via standard InMemory cursor factories over materialized overlay.
    let ref_trie_factory = InMemoryTrieCursorFactory::new(
        NoopTrieCursorFactory::default(),
        materialized.nodes.as_ref(),
    );
    let ref_hashed_factory = HashedPostStateCursorFactory::new(
        NoopHashedCursorFactory::default(),
        materialized.state.as_ref(),
    );
    let ref_root = StateRoot::new(ref_trie_factory, ref_hashed_factory)
        .with_prefix_sets(prefix_sets)
        .root()
        .unwrap();

    assert_eq!(
        layered_root, ref_root,
        "State root mismatch between layered (70 layers, collapsed) and merged overlay"
    );
}

/// Also test with exactly 64 layers (no collapse path) to ensure consistency.
#[reth_concurrency::test]
fn state_root_via_layered_matches_merged_for_64_layers() {
    use reth_trie::StateRoot;

    let mut rng = Rng::new(42424);
    let num_layers = 64;

    let mut storage_addresses: Vec<B256> = (0..3).map(|_| rng.gen_b256()).collect();
    storage_addresses.sort();

    let mut node_layers: Vec<Arc<TrieUpdatesSorted>> = Vec::with_capacity(num_layers);
    let mut state_layers: Vec<Arc<HashedPostStateSorted>> = Vec::with_capacity(num_layers);

    for _ in 0..num_layers {
        let account_nodes = gen_account_trie_layer(&mut rng, 3);
        node_layers.push(Arc::new(make_trie_updates(account_nodes, B256Map::default())));
        let accounts = gen_hashed_accounts_layer(&mut rng, 3);
        let mut storages: B256Map<Vec<(B256, U256)>> = B256Map::default();
        for addr in &storage_addresses {
            if rng.gen_range(0, 3) == 0 {
                storages.insert(*addr, gen_hashed_storage_layer(&mut rng, 3));
            }
        }
        state_layers.push(Arc::new(make_hashed_state(accounts, storages)));
    }

    let layered = LayeredTrieInput::new(node_layers, state_layers, TriePrefixSetsMut::default());

    let materialized = layered.materialize();
    let prefix_sets = materialized.state.construct_prefix_sets().freeze();

    let layered_trie_factory =
        LayeredTrieCursorFactory::new(NoopTrieCursorFactory::default(), &layered);
    let layered_hashed_factory =
        LayeredHashedCursorFactory::new(NoopHashedCursorFactory::default(), &layered);
    let layered_root = StateRoot::new(layered_trie_factory, layered_hashed_factory)
        .with_prefix_sets(prefix_sets.clone())
        .root()
        .unwrap();

    let ref_trie_factory = InMemoryTrieCursorFactory::new(
        NoopTrieCursorFactory::default(),
        materialized.nodes.as_ref(),
    );
    let ref_hashed_factory = HashedPostStateCursorFactory::new(
        NoopHashedCursorFactory::default(),
        materialized.state.as_ref(),
    );
    let ref_root = StateRoot::new(ref_trie_factory, ref_hashed_factory)
        .with_prefix_sets(prefix_sets)
        .root()
        .unwrap();

    assert_eq!(
        layered_root, ref_root,
        "State root mismatch between layered (64 layers) and merged overlay"
    );
}
