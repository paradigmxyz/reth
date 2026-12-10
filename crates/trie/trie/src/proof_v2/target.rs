use crate::{node_iter_v2::CachedHashPolicy, trie_cursor::depth_first};
use reth_trie_common::{Nibbles, ProofV2Target};

// Returns the path of the already-revealed parent branch for a target. `None` means the target
// needs the actual trie root, while `Some(Nibbles::new())` means the root branch is already
// revealed.
#[inline]
fn known_parent_prefix(target: &ProofV2Target) -> Option<Nibbles> {
    target.parent.path(target.key_nibbles)
}

// Returns the direct child of the known parent which contains the target. If there is no known
// parent then the target requires the full trie.
#[inline]
fn target_child_prefix(target: &ProofV2Target) -> Nibbles {
    target
        .parent
        .path_len()
        .map_or_else(Nibbles::new, |parent_len| target.key_nibbles.slice(0..parent_len + 1))
}

/// Describes targets below one direct child of an already-revealed parent and the bounded range
/// traversed to calculate their proofs.
pub(super) struct SubTrieTargets<'a> {
    child_prefix: Nibbles,
    targets: &'a [ProofV2Target],
}

impl<'a> SubTrieTargets<'a> {
    /// Path to the root of the subtrie, or the empty path for a full trie walk.
    pub(super) const fn child_prefix(&self) -> Nibbles {
        self.child_prefix
    }

    /// Targets sorted lexicographically by key.
    pub(super) const fn targets(&self) -> &'a [ProofV2Target] {
        self.targets
    }
}

/// Given a set of [`ProofV2Target`]s, returns an iterator over those same [`ProofV2Target`]s
/// grouped by the direct child of their already-revealed parent. A bounded traversal never
/// reaches that parent or its other children. Targets without a known parent remain grouped
/// together to calculate the root.
pub(super) fn iter_sub_trie_targets(
    targets: &mut [ProofV2Target],
) -> impl Iterator<Item = SubTrieTargets<'_>> {
    // Sort by parent context first so equal parents are contiguous, then by target key so targets
    // below the same direct child are contiguous. `None` and a known root parent remain distinct.
    targets.sort_unstable_by(|a, b| {
        known_parent_prefix(a)
            .cmp(&known_parent_prefix(b))
            .then_with(|| a.key_nibbles.cmp(&b.key_nibbles))
    });

    // A revealed sibling can contain updates that are not present in the database view.
    targets
        .chunk_by_mut(|current, next| target_child_prefix(current) == target_child_prefix(next))
        .map(|targets| SubTrieTargets { child_prefix: target_child_prefix(&targets[0]), targets })
}

/// A forward cursor across the sorted targets within one subtrie.
pub(super) struct TargetsCursor<'a> {
    targets: &'a [ProofV2Target],
    index: usize,
}

impl<'a> TargetsCursor<'a> {
    pub(super) const fn new(targets: &'a [ProofV2Target]) -> Option<Self> {
        if targets.is_empty() {
            None
        } else {
            Some(Self { targets, index: 0 })
        }
    }

    /// Checks whether any target starts with this path. Walk sibling subtries from left to right.
    /// A parent may be checked before descending (the cache lookup) or after visiting its
    /// children (proof retention). Once the cursor advances beyond a subtrie, don't revisit it.
    #[inline]
    pub(super) fn seek_prefix(&mut self, path: &Nibbles) -> bool {
        while !self.targets[self.index].key_nibbles.starts_with(path) {
            if self
                .targets
                .get(self.index + 1)
                .is_none_or(|next| depth_first::cmp(path, &next.key_nibbles).is_lt())
            {
                return false
            }
            self.index += 1;
        }
        true
    }
}

impl CachedHashPolicy for Option<TargetsCursor<'_>> {
    #[inline]
    fn must_descend(&mut self, path: &Nibbles) -> bool {
        self.as_mut().is_some_and(|targets| targets.seek_prefix(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use reth_trie_common::ProofV2TargetParent;

    #[test]
    fn test_iter_sub_trie_targets() {
        // Helper to create nibbles from hex string (each character is a nibble)
        let nibbles = |hex: &str| -> Nibbles {
            if hex.is_empty() {
                return Nibbles::new();
            }
            format!("0x{}", hex).parse().expect("valid nibbles hex string")
        };

        // Test cases: (input_targets, expected_output)
        // Expected output format:
        // Vec<(known_parent_prefix_hex, lower_bound_hex, upper_bound_hex, Vec<key_hex>)>
        let test_cases = vec![
            // Empty targets.
            (vec![], vec![]),
            // A root traversal stays unbounded and sorts its targets.
            (
                vec![
                    ProofV2Target::new(B256::repeat_byte(0x21)),
                    ProofV2Target::new(B256::repeat_byte(0x20)),
                ],
                vec![(
                    None,
                    "",
                    None,
                    vec![
                        "2020202020202020202020202020202020202020202020202020202020202020",
                        "2121212121212121212121212121212121212121212121212121212121212121",
                    ],
                )],
            ),
            // Targets below children 0 and f of parent 2 use separate ranges.
            (
                vec![
                    ProofV2Target::new(B256::repeat_byte(0x20))
                        .with_parent(ProofV2TargetParent::new(1)),
                    ProofV2Target::new(B256::repeat_byte(0x2f))
                        .with_parent(ProofV2TargetParent::new(1)),
                    ProofV2Target::new(B256::repeat_byte(0x40))
                        .with_parent(ProofV2TargetParent::new(1)),
                ],
                vec![
                    (
                        Some("2"),
                        "20",
                        Some("21"),
                        vec!["2020202020202020202020202020202020202020202020202020202020202020"],
                    ),
                    (
                        Some("2"),
                        "2f",
                        Some("3"),
                        vec!["2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f"],
                    ),
                    (
                        Some("4"),
                        "40",
                        Some("41"),
                        vec!["4040404040404040404040404040404040404040404040404040404040404040"],
                    ),
                ],
            ),
            // Nested parent paths remain separate groups.
            (
                vec![
                    ProofV2Target::new(B256::repeat_byte(0x20))
                        .with_parent(ProofV2TargetParent::new(1)),
                    ProofV2Target::new(B256::repeat_byte(0x2f))
                        .with_parent(ProofV2TargetParent::new(2)),
                ],
                vec![
                    (
                        Some("2"),
                        "20",
                        Some("21"),
                        vec!["2020202020202020202020202020202020202020202020202020202020202020"],
                    ),
                    (
                        Some("2f"),
                        "2f2",
                        Some("2f3"),
                        vec!["2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f2f"],
                    ),
                ],
            ),
            // A known-root child f range is unbounded.
            (
                vec![
                    ProofV2Target::new(B256::repeat_byte(0x20))
                        .with_parent(ProofV2TargetParent::new(0)),
                    ProofV2Target::new(B256::repeat_byte(0xf0))
                        .with_parent(ProofV2TargetParent::new(0)),
                ],
                vec![
                    (
                        Some(""),
                        "2",
                        Some("3"),
                        vec!["2020202020202020202020202020202020202020202020202020202020202020"],
                    ),
                    (
                        Some(""),
                        "f",
                        None,
                        vec!["f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0"],
                    ),
                ],
            ),
            // Parent ordering can make traversal ranges move backwards (4 then 20).
            (
                vec![
                    ProofV2Target::new(B256::repeat_byte(0x20))
                        .with_parent(ProofV2TargetParent::new(1)),
                    ProofV2Target::new(B256::repeat_byte(0x40))
                        .with_parent(ProofV2TargetParent::new(0)),
                ],
                vec![
                    (
                        Some(""),
                        "4",
                        Some("5"),
                        vec!["4040404040404040404040404040404040404040404040404040404040404040"],
                    ),
                    (
                        Some("2"),
                        "20",
                        Some("21"),
                        vec!["2020202020202020202020202020202020202020202020202020202020202020"],
                    ),
                ],
            ),
            // Root and root-parent targets are distinct despite sharing a prefix.
            (
                vec![
                    ProofV2Target::new(B256::repeat_byte(0x20)),
                    ProofV2Target::new(B256::repeat_byte(0x40))
                        .with_parent(ProofV2TargetParent::new(0)),
                ],
                vec![
                    (
                        None,
                        "",
                        None,
                        vec!["2020202020202020202020202020202020202020202020202020202020202020"],
                    ),
                    (
                        Some(""),
                        "4",
                        Some("5"),
                        vec!["4040404040404040404040404040404040404040404040404040404040404040"],
                    ),
                ],
            ),
        ];

        for (i, (mut input_targets, expected)) in test_cases.into_iter().enumerate() {
            let actual = iter_sub_trie_targets(&mut input_targets)
                .map(|sub_trie| {
                    let lower = sub_trie.child_prefix();
                    (
                        known_parent_prefix(&sub_trie.targets[0]),
                        lower,
                        lower.next_without_prefix(),
                        sub_trie
                            .targets
                            .iter()
                            .map(|target| target.key_nibbles)
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>();
            let expected = expected
                .into_iter()
                .map(|(parent_prefix, lower_bound, upper_bound, keys)| {
                    (
                        parent_prefix.map(nibbles),
                        nibbles(lower_bound),
                        upper_bound.map(nibbles),
                        keys.into_iter().map(nibbles).collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>();

            assert_eq!(actual, expected, "test case {}", i + 1);
        }
    }

    #[test]
    fn test_target_cursor_accepts_parent_before_or_after_its_children() {
        let targets = [0x10, 0x22, 0x30].map(|byte| ProofV2Target::new(B256::repeat_byte(byte)));
        let parent = Nibbles::from_nibbles([2]);
        let before = Nibbles::from_nibbles([2, 1]);
        let through = Nibbles::from_nibbles([2, 2]);
        let after = Nibbles::from_nibbles([2, 3]);

        for parent_first in [true, false] {
            let mut cursor = TargetsCursor::new(&targets).unwrap();
            if parent_first {
                assert!(cursor.seek_prefix(&parent));
            }
            assert!(!cursor.seek_prefix(&before));
            assert!(cursor.seek_prefix(&through));
            assert!(!cursor.seek_prefix(&after));
            if !parent_first {
                assert!(cursor.seek_prefix(&parent));
            }
            assert!(cursor.seek_prefix(&Nibbles::from_nibbles([3])));
        }
    }
}
