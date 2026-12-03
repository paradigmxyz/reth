//! Tests for leaf value sizes, extension-heavy key sets and deletions down to a single leaf or an
//! empty trie, checked against an [`alloy_trie::HashBuilder`] reference over raw byte values.
//!
//! [`SuiteTestHarness`] stores `U256` slots, whose leaves are at most 33 bytes of value. Account
//! leaves carry 70-110 bytes, and leaves over 136 bytes of RLP need two Keccak-256 blocks, so these
//! tests drive the trie with arbitrary byte values and generate their own proofs.

use super::*;
use alloy_primitives::map::HashMap;
use alloy_rlp::Decodable;
use alloy_trie::{proof::ProofRetainer, BranchNodeCompact, HashBuilder};
use rand::{rngs::StdRng, seq::SliceRandom, Rng, SeedableRng};
use reth_trie_common::BranchNodeMasks;

/// Reference trie over raw leaf values.
#[derive(Debug, Default, Clone)]
struct BytesTrie {
    leaves: BTreeMap<B256, Vec<u8>>,
}

impl BytesTrie {
    /// Builds the trie with a hash builder that records branch nodes and retains proofs for
    /// `targets`.
    fn build(
        &self,
        targets: Vec<Nibbles>,
    ) -> (B256, HashMap<Nibbles, BranchNodeCompact>, HashBuilder) {
        let mut hb = HashBuilder::default()
            .with_updates(true)
            .with_proof_retainer(ProofRetainer::new(targets));
        for (key, value) in &self.leaves {
            hb.add_leaf(Nibbles::unpack(key), value);
        }
        let root = hb.root();
        let (hb, mut nodes) = hb.split();
        // The sparse trie never records the root branch.
        nodes.remove(&Nibbles::default());
        (root, nodes, hb)
    }

    fn root_and_nodes(&self) -> (B256, BTreeMap<Nibbles, BranchNodeCompact>) {
        let (root, nodes, _) = self.build(Vec::new());
        (root, nodes.into_iter().collect())
    }

    /// Returns proof nodes for `targets` in the shape the V2 proof calculator emits: every node on
    /// the way to each target, each extension together with its branch child, and branch masks
    /// as stored in the database.
    fn proof(&self, targets: &[Nibbles]) -> Vec<ProofTrieNode> {
        let mut targets = targets.to_vec();
        loop {
            let (_, nodes, mut hb) = self.build(targets.clone());
            let proof = hb.take_proof_nodes().into_inner();
            let mut decoded: Vec<ProofTrieNode> = proof
                .into_iter()
                .map(|(path, rlp)| {
                    let node = TrieNode::decode(&mut &rlp[..]).expect("valid proof node");
                    let masks = matches!(node, TrieNode::Branch(_)).then(|| {
                        nodes
                            .get(&path)
                            .map(|n| BranchNodeMasks {
                                hash_mask: n.hash_mask,
                                tree_mask: n.tree_mask,
                            })
                            .unwrap_or_default()
                    });
                    ProofTrieNode { path, node, masks }
                })
                .collect();
            decoded.sort_by_key(|node| node.path);

            // A target that diverges inside an extension does not reach its branch; ask for it.
            let missing: Vec<Nibbles> = decoded
                .iter()
                .filter_map(|node| match &node.node {
                    TrieNode::Extension(ext) => {
                        let child = node.path.join(&ext.key);
                        (!decoded.iter().any(|n| n.path == child)).then_some(child)
                    }
                    _ => None,
                })
                .collect();
            if missing.is_empty() {
                if decoded.is_empty() {
                    decoded.push(ProofTrieNode::empty());
                }
                return decoded;
            }
            targets.extend(missing);
        }
    }

    fn apply(&mut self, changes: &BTreeMap<B256, Vec<u8>>) {
        for (key, value) in changes {
            if value.is_empty() {
                self.leaves.remove(key);
            } else {
                self.leaves.insert(*key, value.clone());
            }
        }
    }
}

/// Drives a sparse trie through rounds of changes, checking every root and the stored branch
/// nodes (the database after applying each round's `take_updates`) against [`BytesTrie`].
struct Driver<T> {
    trie: T,
    reference: BytesTrie,
    db: BTreeMap<Nibbles, BranchNodeCompact>,
    round: u64,
}

impl<T: SparseTrie> Driver<T> {
    fn new(leaves: BTreeMap<B256, Vec<u8>>, new_trie: fn() -> T) -> Self {
        let reference = BytesTrie { leaves };
        let (_, db) = reference.root_and_nodes();
        let mut root_nodes = reference.proof(&[Nibbles::default()]);
        let mut trie = new_trie();
        trie.set_root(&mut root_nodes, true).expect("set_root should succeed");
        Self { trie, reference, db, round: 0 }
    }

    /// Applies `changes` (an empty value deletes), revealing proofs as the trie asks for them,
    /// then checks the root and stored nodes. With `prune`, everything older than this round is
    /// pruned afterwards.
    fn apply(&mut self, changes: BTreeMap<B256, Vec<u8>>, prune: bool) {
        let mut updates: B256Map<LeafUpdate> =
            changes.iter().map(|(k, v)| (*k, LeafUpdate::Changed(v.clone()))).collect();
        loop {
            let mut targets = Vec::new();
            self.trie
                .update_leaves(&mut updates, |key, _| targets.push(Nibbles::unpack(key)))
                .expect("update_leaves should succeed");
            if targets.is_empty() {
                break;
            }
            let mut proof = self.reference.proof(&targets);
            self.trie.reveal_nodes(&mut proof).expect("reveal_nodes should succeed");
        }
        assert!(updates.is_empty(), "every update applies once its proofs are revealed");

        self.reference.apply(&changes);
        self.round += 1;
        let root = self.trie.root(epoch(self.round));
        let (expected_root, expected_nodes) = self.reference.root_and_nodes();
        assert_eq!(root, expected_root, "root mismatch in round {}", self.round);

        let trie_updates = self.trie.take_updates();
        for path in &trie_updates.removed_nodes {
            self.db.remove(path);
        }
        for (path, node) in trie_updates.updated_nodes {
            self.db.insert(path, node);
        }
        pretty_assertions::assert_eq!(
            self.db,
            expected_nodes,
            "stored branch nodes mismatch in round {}",
            self.round
        );

        if prune {
            self.trie.prune(epoch(self.round));
        }
    }
}

fn random_value(rng: &mut StdRng, len: std::ops::RangeInclusive<usize>) -> Vec<u8> {
    let len = rng.random_range(len);
    // Any bytes do; an empty value would mean a deletion.
    (0..len).map(|_| rng.random::<u8>() | 1).collect()
}

fn random_key(rng: &mut StdRng) -> B256 {
    B256::from(rng.random::<[u8; 32]>())
}

/// Builds a round of changes: `modify` existing keys get new values, `delete` existing keys are
/// removed, `insert` fresh keys are added.
fn changes(
    rng: &mut StdRng,
    existing: &BTreeMap<B256, Vec<u8>>,
    modify: usize,
    delete: usize,
    insert: impl IntoIterator<Item = B256>,
    value_len: std::ops::RangeInclusive<usize>,
) -> BTreeMap<B256, Vec<u8>> {
    let mut keys: Vec<B256> = existing.keys().copied().collect();
    keys.shuffle(rng);
    let mut changes = BTreeMap::new();
    for key in keys.iter().take(modify) {
        changes.insert(*key, random_value(rng, value_len.clone()));
    }
    for key in keys.iter().skip(modify).take(delete) {
        changes.insert(*key, Vec::new());
    }
    for key in insert {
        changes.insert(key, random_value(rng, value_len.clone()));
    }
    changes
}

/// Account-sized leaf values (70-110 bytes) and values over 136 bytes, so leaf RLP spans one and
/// two Keccak-256 blocks, through inserts, updates, deletions and pruning between rounds.
pub(super) fn test_account_sized_and_multi_block_leaf_values<T: SparseTrie>(new_trie: fn() -> T) {
    let mut rng = StdRng::seed_from_u64(1);
    let leaves: BTreeMap<B256, Vec<u8>> =
        (0..400).map(|_| (random_key(&mut rng), random_value(&mut rng, 70..=110))).collect();
    let mut driver = Driver::new(leaves, new_trie);

    for (round, value_len) in
        [70..=110, 137..=300, 70..=110, 130..=145, 1..=200, 137..=300].into_iter().enumerate()
    {
        let fresh: Vec<B256> = (0..20).map(|_| random_key(&mut rng)).collect();
        let changes = changes(&mut rng, &driver.reference.leaves, 40, 15, fresh, value_len);
        driver.apply(changes, round % 2 == 1);
    }
}

/// Keys that share long prefixes produce long extensions and deep, narrow branches. Inserting
/// and deleting inside those prefixes splits extensions and merges branches back into them.
pub(super) fn test_extension_heavy_trie<T: SparseTrie>(new_trie: fn() -> T) {
    let mut rng = StdRng::seed_from_u64(2);
    // A key sharing the first `shared` nibbles of `base`, random after them.
    let key_near = |rng: &mut StdRng, base: &B256, shared: usize| {
        let mut nibbles = Nibbles::unpack(base);
        let random = Nibbles::unpack(random_key(rng));
        nibbles.truncate(shared);
        nibbles.extend(&random.slice(shared..));
        B256::from_slice(&nibbles.pack())
    };

    let bases: Vec<B256> = (0..4).map(|_| random_key(&mut rng)).collect();
    let mut leaves = BTreeMap::new();
    for (i, base) in bases.iter().enumerate() {
        for shared in [8 + i * 13, 30 + i * 7, 60, 63] {
            for _ in 0..3 {
                leaves.insert(key_near(&mut rng, base, shared), random_value(&mut rng, 40..=120));
            }
        }
    }
    let mut driver = Driver::new(leaves, new_trie);

    for round in 0..6 {
        let fresh: Vec<B256> = (0..8)
            .map(|_| {
                let base = bases[rng.random_range(0..bases.len())];
                let shared = rng.random_range(1..64);
                key_near(&mut rng, &base, shared)
            })
            .collect();
        let changes = changes(&mut rng, &driver.reference.leaves, 4, 6, fresh, 40..=200);
        driver.apply(changes, round % 2 == 0);
    }
}

/// Deleting all but one leaf collapses every branch into a single root leaf, and deleting that
/// leaf leaves the empty root, removing every stored branch node on the way.
pub(super) fn test_deletions_collapse_to_root_leaf_then_empty<T: SparseTrie>(new_trie: fn() -> T) {
    let mut rng = StdRng::seed_from_u64(3);
    let leaves: BTreeMap<B256, Vec<u8>> =
        (0..150).map(|_| (random_key(&mut rng), random_value(&mut rng, 70..=160))).collect();
    let mut keys: Vec<B256> = leaves.keys().copied().collect();
    keys.shuffle(&mut rng);
    let mut driver = Driver::new(leaves, new_trie);

    // Delete in a few rounds, pruning in between so later deletions need fresh proofs.
    let last = keys.pop().unwrap();
    for (round, chunk) in keys.chunks(50).enumerate() {
        let deletes = chunk.iter().map(|key| (*key, Vec::new())).collect();
        driver.apply(deletes, round % 2 == 0);
    }
    assert_eq!(driver.reference.leaves.len(), 1);
    assert!(driver.db.is_empty(), "a single-leaf trie stores no branch nodes");

    driver.apply(BTreeMap::from([(last, Vec::new())]), false);
    assert_eq!(driver.trie.root(epoch(driver.round)), EMPTY_ROOT_HASH);
}
