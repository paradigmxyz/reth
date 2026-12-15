use super::*;
use reth_execution_errors::SparseTrieErrorKind;
use reth_trie_sparse::{RevealableSparseTrie, SparseTrieUpdates};

/// Branch root initializes correctly and produces correct hash.
///
/// Two leaves whose first nibbles differ produce a branch root node.
/// After `set_root` + `reveal_nodes`, `root()` must match the reference hash.
pub(super) fn test_set_root_with_branch_node<T: SparseTrie>(new_trie: fn() -> T) {
    // Keys whose first nibbles differ → branch at root.
    let mut key_a = B256::ZERO;
    key_a.0[0] = 0x10; // first nibble = 1
    let mut key_b = B256::ZERO;
    key_b.0[0] = 0x20; // first nibble = 2
    let storage: BTreeMap<B256, U256> =
        BTreeMap::from([(key_a, U256::from(100)), (key_b, U256::from(200))]);

    let harness = SuiteTestHarness::new(storage);
    let mut trie: T = harness.init_trie_fully_revealed(true, new_trie);
    let root = trie.root(epoch(0));
    assert_eq!(root, harness.original_root());
}

/// Single-leaf root initializes correctly.
///
/// A single key-value pair produces a leaf root node. After `set_root` + `root()`,
/// the hash must match the reference trie.
pub(super) fn test_set_root_with_leaf_node<T: SparseTrie>(new_trie: fn() -> T) {
    let storage: BTreeMap<B256, U256> = BTreeMap::from([(B256::ZERO, U256::from(42))]);

    let harness = SuiteTestHarness::new(storage);
    let mut trie = (new_trie)();
    trie.set_root(harness.root_node(), true).expect("set_root should succeed");
    let root = trie.root(epoch(0));
    assert_eq!(root, harness.original_root());
}

/// Extension root (shared prefix) initializes correctly.
///
/// Two keys sharing a long common prefix produce an extension root node.
/// After `set_root` + `reveal_nodes`, `root()` must match the reference hash.
pub(super) fn test_set_root_with_extension_node<T: SparseTrie + Default>(new_trie: fn() -> T) {
    // Keys that share first byte 0xAB → extension root.
    let mut key_a = B256::ZERO;
    key_a.0[0] = 0xAB;
    let mut key_b = B256::ZERO;
    key_b.0[0] = 0xAB;
    key_b.0[31] = 0x01;
    let storage: BTreeMap<B256, U256> =
        BTreeMap::from([(key_a, U256::from(100)), (key_b, U256::from(200))]);

    let harness = SuiteTestHarness::new(storage);
    let mut trie = (new_trie)();
    let root = harness.root_node();
    let TrieNode::Extension(extension) = &root.node else {
        panic!("fixture root must be an extension");
    };
    let mut invalid_child = root.clone();
    invalid_child.path = extension.key;
    trie.set_root(root.clone(), true).unwrap();
    let error = trie.reveal_nodes(&mut [root.clone(), invalid_child.clone()]).unwrap_err();
    match error.kind() {
        SparseTrieErrorKind::Reveal { path, node } => {
            assert_eq!(*path, Nibbles::default());
            assert_eq!(format!("{node:?}"), format!("{extension:?}"));
        }
        other => panic!("expected Reveal error, got {other:?}"),
    }
    assert_eq!(trie.take_updates(), SparseTrieUpdates::default());

    // Batch initialization must validate the extension even when its child is revealed later.
    let mut invalid_leaf =
        SuiteTestHarness::new(BTreeMap::from([(B256::ZERO, U256::ONE)])).root_node();
    invalid_leaf.path = extension.key;
    for child in [invalid_child.clone(), invalid_leaf] {
        for reused in [false, true] {
            let mut wrapped = if reused {
                RevealableSparseTrie::Blind(Some(Box::new(new_trie())))
            } else {
                RevealableSparseTrie::<T>::blind()
            };
            let wrapped_error = wrapped
                .reveal_v2_proof_nodes(&mut [root.clone(), child.clone()], true)
                .unwrap_err();
            assert_eq!(wrapped_error.to_string(), error.to_string());
            assert!(wrapped.is_blind());
            let replacement = SuiteTestHarness::new(BTreeMap::from([(B256::ZERO, U256::from(7))]));
            wrapped.reveal_v2_proof_nodes(&mut [replacement.root_node()], false).unwrap();
            assert_eq!(
                wrapped.as_revealed_mut().unwrap().root(epoch(0)),
                replacement.original_root()
            );
            let subsequent_error = wrapped
                .reveal_v2_proof_nodes(&mut [root.clone(), child.clone()], true)
                .unwrap_err();
            assert_eq!(subsequent_error.to_string(), error.to_string());
            assert!(!wrapped.is_blind());
            assert_eq!(
                wrapped.as_revealed_mut().unwrap().root(epoch(1)),
                replacement.original_root()
            );
        }
    }

    // Rejecting a malformed child must preserve the root's retention policy.
    let mut storage = harness.storage().clone();
    storage.extend([
        (B256::right_padding_from(&[0x12, 0x31]), U256::ONE),
        (B256::right_padding_from(&[0x12, 0x32]), U256::from(2)),
        (B256::right_padding_from(&[0x12, 0x31, 0x10]), U256::from(3)),
    ]);
    let probe_harness = SuiteTestHarness::new(storage);
    for retain_updates in [false, true] {
        let mut probe = (new_trie)();
        probe.set_root(root.clone(), retain_updates).unwrap();
        let probe_error =
            probe.reveal_nodes(&mut [root.clone(), invalid_child.clone()]).unwrap_err();
        assert_eq!(probe_error.to_string(), error.to_string());
        // Reveal the valid original proof without resetting the retention policy.
        let (mut original, _) = harness.proof_v2(
            &mut harness.storage().keys().copied().map(ProofV2Target::new).collect::<Vec<_>>(),
        );
        probe.reveal_nodes(&mut original).unwrap();
        let mut updates = SuiteTestHarness::leaf_updates(probe_harness.storage());
        probe
            .update_leaves(&mut updates, |_, _| {
                panic!("insertion into a fully revealed trie needs no proof")
            })
            .unwrap();
        assert!(updates.is_empty());
        assert_eq!(probe.root(epoch(1)), probe_harness.original_root());
        let updates = probe.take_updates();
        assert_eq!(updates.updated_nodes.is_empty(), !retain_updates);
        assert!(updates.removed_nodes.is_empty());
    }

    // A rejected malformed child must not prevent revealing the valid calculator pair.
    let mut missing = key_a;
    missing.0[31] = 0x02;
    let (mut nodes, _) = harness.proof_v2(&mut [ProofV2Target::new(missing)]);
    assert_eq!(nodes.len(), 2);
    assert_eq!(nodes[1], root);
    assert_eq!(nodes[0].path, extension.key);
    assert_eq!(nodes[0].path.len(), 63);
    let TrieNode::Branch(branch) = &nodes[0].node else {
        panic!("fixture extension child must be a branch");
    };
    let leaf_hash =
        branch.stack[0].as_hash().unwrap_or_else(|| keccak256(branch.stack[0].as_slice()));
    trie.reveal_nodes(&mut nodes).unwrap();
    assert_eq!(
        trie.find_leaf(&Nibbles::unpack(key_a), None),
        Err(LeafLookupError::BlindedNode { path: Nibbles::unpack(key_a), hash: leaf_hash })
    );
    assert_eq!(trie.root(epoch(0)), harness.original_root());
    assert_eq!(trie.root_epoch(), Some(TrieNodeEpoch::UNMODIFIED));
    assert_eq!(trie.take_updates(), SparseTrieUpdates::default());
}

/// `retain_updates=true` enables update tracking.
///
/// When `set_root` is called with `retain_updates = true`, subsequent mutations
/// should be tracked and `take_updates()` should return non-empty results.
pub(super) fn test_set_root_retains_updates_when_requested<T: SparseTrie>(new_trie: fn() -> T) {
    // Build a trie with enough leaves to produce non-root branch nodes with hash children.
    // We need leaves sharing a prefix nibble so that intermediate branch nodes are created,
    // and enough entries that children are hashed (RLP ≥ 32 bytes).
    let mut storage: BTreeMap<B256, U256> = BTreeMap::new();
    for i in 0u8..16 {
        let mut key = B256::ZERO;
        key.0[0] = 0x10; // shared first nibble → branch at nibble 1
        key.0[1] = i * 16; // differ in second nibble → branch below
        storage.insert(key, U256::from(i as u64 + 1));
    }

    let harness = SuiteTestHarness::new(storage);
    let mut trie: T = harness.init_trie_fully_revealed(true, new_trie);

    // Compute root once so branch hashes are cached.
    let _ = trie.root(epoch(0));

    // Add a new leaf under the same prefix so non-root branch nodes change.
    let mut new_key = B256::ZERO;
    new_key.0[0] = 0x10;
    new_key.0[1] = 0xFF;
    let changeset: BTreeMap<B256, U256> = BTreeMap::from([(new_key, U256::from(100))]);
    let mut leaf_updates = SuiteTestHarness::leaf_updates(&changeset);
    harness.reveal_and_update(&mut trie, &mut leaf_updates);

    // Compute root to finalize hashes and generate update actions.
    let _ = trie.root(epoch(0));

    // take_updates should return non-empty updates.
    let updates = trie.take_updates();
    assert!(
        !updates.updated_nodes.is_empty() || !updates.removed_nodes.is_empty(),
        "take_updates should be non-empty when retain_updates=true: updated={}, removed={}",
        updates.updated_nodes.len(),
        updates.removed_nodes.len(),
    );
}

/// `retain_updates=false` disables update tracking.
///
/// When `set_root` is called with `retain_updates = false`, `take_updates()` should
/// return an empty `SparseTrieUpdates` even after mutations.
pub(super) fn test_set_root_does_not_retain_updates_when_not_requested<T: SparseTrie>(
    new_trie: fn() -> T,
) {
    let mut key_a = B256::ZERO;
    key_a.0[0] = 0x10;
    let mut key_b = B256::ZERO;
    key_b.0[0] = 0x20;
    let mut key_c = B256::ZERO;
    key_c.0[0] = 0x30;
    let storage: BTreeMap<B256, U256> =
        BTreeMap::from([(key_a, U256::ONE), (key_b, U256::from(2)), (key_c, U256::from(3))]);

    let harness = SuiteTestHarness::new(storage);
    // retain_updates = false
    let mut trie: T = harness.init_trie_fully_revealed(false, new_trie);

    // Modify a leaf.
    let changeset: BTreeMap<B256, U256> = BTreeMap::from([(key_a, U256::from(99))]);
    let mut leaf_updates = SuiteTestHarness::leaf_updates(&changeset);
    harness.reveal_and_update(&mut trie, &mut leaf_updates);

    let _ = trie.root(epoch(0));

    let updates = trie.take_updates();
    assert!(
        updates.updated_nodes.is_empty() && updates.removed_nodes.is_empty(),
        "take_updates should be empty when retain_updates=false: updated={}, removed={}",
        updates.updated_nodes.len(),
        updates.removed_nodes.len(),
    );
}

/// `EmptyRoot` produces `EMPTY_ROOT_HASH`.
///
/// Setting the root to `TrieNode::EmptyRoot` should leave the trie in its initial
/// empty state, returning `EMPTY_ROOT_HASH` from `root()`.
pub(super) fn test_set_root_with_empty_root<T: SparseTrie>(new_trie: fn() -> T) {
    let mut trie = (new_trie)();
    trie.set_root(ProofTrieNode::empty(), true).expect("set_root should succeed");
    assert_eq!(trie.root(epoch(0)), EMPTY_ROOT_HASH);
}
