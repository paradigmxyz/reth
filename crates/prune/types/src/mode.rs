use crate::{segment::PrunePurpose, PruneSegment, PruneSegmentError};
use alloy_primitives::BlockNumber;

/// Prune mode.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[cfg_attr(any(test, feature = "test-utils"), derive(arbitrary::Arbitrary))]
#[cfg_attr(any(test, feature = "reth-codec"), derive(reth_codecs::Compact))]
#[cfg_attr(any(test, feature = "reth-codec"), reth_codecs::add_arbitrary_tests(compact))]
#[cfg_attr(any(test, feature = "serde"), derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(any(test, feature = "serde"), serde(rename_all = "lowercase"))]
pub enum PruneMode {
    /// Prune all blocks.
    Full,
    /// Prune blocks before the `head-N` block number. In other words, keep last N + 1 blocks.
    Distance(u64),
    /// Prune blocks before the specified block number. The specified block number is not pruned.
    Before(BlockNumber),
}

#[cfg(any(test, feature = "test-utils"))]
#[expect(clippy::derivable_impls)]
impl Default for PruneMode {
    fn default() -> Self {
        Self::Full
    }
}

impl PruneMode {
    /// Prune blocks up to the specified block number. The specified block number is also pruned.
    ///
    /// This acts as `PruneMode::Before(block_number + 1)`.
    pub const fn before_inclusive(block_number: BlockNumber) -> Self {
        Self::Before(block_number + 1)
    }

    /// Returns block up to which variant pruning needs to be done, inclusive, according to the
    /// provided tip.
    pub fn prune_target_block(
        &self,
        tip: BlockNumber,
        segment: PruneSegment,
        purpose: PrunePurpose,
    ) -> Result<Option<(BlockNumber, Self)>, PruneSegmentError> {
        self.prune_target_block_with_min(tip, segment, purpose, None)
    }

    /// Like [`prune_target_block`](Self::prune_target_block), but accepts an optional
    /// `min_blocks_override` that replaces the segment's default minimum.
    pub fn prune_target_block_with_min(
        &self,
        tip: BlockNumber,
        segment: PruneSegment,
        purpose: PrunePurpose,
        min_blocks_override: Option<u64>,
    ) -> Result<Option<(BlockNumber, Self)>, PruneSegmentError> {
        let min_blocks = min_blocks_override.unwrap_or_else(|| segment.min_blocks());
        let result = match self {
            Self::Full if min_blocks == 0 => Some((tip, *self)),
            // For segments with min_blocks > 0, Full mode behaves like Distance(min_blocks)
            Self::Full if min_blocks <= tip => Some((tip - min_blocks, *self)),
            Self::Full => None, // Nothing to prune yet
            Self::Distance(distance) if *distance > tip => None, // Nothing to prune yet
            Self::Distance(distance) if *distance >= min_blocks => Some((tip - distance, *self)),
            Self::Before(n) if purpose.is_static_file() && tip.checked_add(1) == Some(*n) => Some((tip, *self)),
            Self::Before(n) if *n == 0 || *n > tip => None,
            Self::Before(n) => (tip - n >= min_blocks).then(|| (*n - 1, *self)),
            _ => return Err(PruneSegmentError::Configuration(segment)),
        };
        Ok(result)
    }

    /// Check if target block should be pruned according to the provided prune mode and tip.
    pub const fn should_prune(&self, block: BlockNumber, tip: BlockNumber) -> bool {
        match self {
            Self::Full => true,
            Self::Distance(distance) => {
                if *distance > tip {
                    return false
                }
                block < tip - *distance
            }
            Self::Before(n) => *n > block,
        }
    }

    /// Returns true if the prune mode is [`PruneMode::Full`].
    pub const fn is_full(&self) -> bool {
        matches!(self, Self::Full)
    }

    /// Returns true if the prune mode is [`PruneMode::Distance`].
    pub const fn is_distance(&self) -> bool {
        matches!(self, Self::Distance(_))
    }

    /// Returns the next block number that will EVENTUALLY be pruned after the given checkpoint. It
    /// should not be used to find if there are blocks to be pruned right now. For that, use
    /// [`Self::prune_target_block`].
    ///
    /// This is independent of the current tip and indicates what block is next in the pruning
    /// sequence according to this mode's configuration. Returns `None` if no more blocks will
    /// be pruned (i.e., the mode has reached its target).
    ///
    /// # Examples
    ///
    /// - `Before(10)` with checkpoint at block 5 returns `Some(6)`
    /// - `Before(10)` with checkpoint at block 9 returns `None` (done)
    /// - `Distance(100)` with checkpoint at block 1000 returns `Some(1001)` (always has more)
    /// - `Full` always returns the next block after checkpoint
    pub const fn next_pruned_block(&self, checkpoint: Option<BlockNumber>) -> Option<BlockNumber> {
        let next = match checkpoint {
            Some(c) => c + 1,
            None => 0,
        };

        match self {
            Self::Before(n) => {
                if next < *n {
                    Some(next)
                } else {
                    None
                }
            }
            Self::Distance(_) | Self::Full => Some(next),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{PruneMode, PrunePurpose, PruneSegment, MINIMUM_UNWIND_SAFE_DISTANCE};
    use assert_matches::assert_matches;
    use serde::Deserialize;

    #[test]
    fn test_prune_target_block() {
        let tip = 20000;
        let segment = PruneSegment::AccountHistory;

        let tests = vec![
            // Full mode with min_blocks > 0 behaves like Distance(min_blocks)
            (PruneMode::Full, Ok(Some(tip - segment.min_blocks()))),
            // Nothing to prune
            (PruneMode::Distance(tip + 1), Ok(None)),
            (
                PruneMode::Distance(segment.min_blocks() + 1),
                Ok(Some(tip - (segment.min_blocks() + 1))),
            ),
            // Nothing to prune
            (PruneMode::Before(tip + 1), Ok(None)),
            (
                PruneMode::Before(tip - MINIMUM_UNWIND_SAFE_DISTANCE),
                Ok(Some(tip - MINIMUM_UNWIND_SAFE_DISTANCE - 1)),
            ),
            (
                PruneMode::Before(tip - MINIMUM_UNWIND_SAFE_DISTANCE - 1),
                Ok(Some(tip - MINIMUM_UNWIND_SAFE_DISTANCE - 2)),
            ),
            // Nothing to prune
            (PruneMode::Before(tip - 1), Ok(None)),
            // Nothing is before genesis
            (PruneMode::Before(0), Ok(None)),
            (PruneMode::Before(1), Ok(Some(0))),
        ];

        for (index, (mode, expected_result)) in tests.into_iter().enumerate() {
            assert_eq!(
                mode.prune_target_block(tip, segment, PrunePurpose::User),
                expected_result.map(|r| r.map(|b| (b, mode))),
                "Test {} failed",
                index + 1,
            );
        }

        // Test for a scenario where there are no minimum blocks and Full can be used
        assert_eq!(
            PruneMode::Full.prune_target_block(
                tip,
                PruneSegment::TransactionLookup,
                PrunePurpose::User
            ),
            Ok(Some((tip, PruneMode::Full))),
        );
    }

    #[test]
    fn test_should_prune() {
        let tip = 20000;
        let should_prune = true;

        let tests = vec![
            (PruneMode::Distance(tip + 1), 1, !should_prune),
            (
                PruneMode::Distance(MINIMUM_UNWIND_SAFE_DISTANCE + 1),
                tip - MINIMUM_UNWIND_SAFE_DISTANCE - 1,
                !should_prune,
            ),
            (
                PruneMode::Distance(MINIMUM_UNWIND_SAFE_DISTANCE + 1),
                tip - MINIMUM_UNWIND_SAFE_DISTANCE - 2,
                should_prune,
            ),
            (PruneMode::Before(tip + 1), 1, should_prune),
            (PruneMode::Before(tip + 1), tip + 1, !should_prune),
        ];

        for (index, (mode, block, expected_result)) in tests.into_iter().enumerate() {
            assert_eq!(mode.should_prune(block, tip), expected_result, "Test {} failed", index + 1,);
        }
    }

    #[test]
    fn prune_mode_deserialize() {
        #[derive(Debug, Deserialize)]
        struct Config {
            a: Option<PruneMode>,
            b: Option<PruneMode>,
            c: Option<PruneMode>,
            d: Option<PruneMode>,
        }

        let toml_str = r#"
        a = "full"
        b = { distance = 10 }
        c = { before = 20 }
    "#;

        assert_matches!(
            toml::from_str(toml_str),
            Ok(Config {
                a: Some(PruneMode::Full),
                b: Some(PruneMode::Distance(10)),
                c: Some(PruneMode::Before(20)),
                d: None
            })
        );
    }

    #[test]
    fn test_prune_target_block_tip_u64_max_before() {
        let mode = PruneMode::Before(0);
        let result =
            mode.prune_target_block(u64::MAX, PruneSegment::Headers, PrunePurpose::StaticFile);
        assert_eq!(result, Ok(None));

        let mode_one = PruneMode::Before(1);
        let result_one =
            mode_one.prune_target_block(u64::MAX, PruneSegment::Headers, PrunePurpose::StaticFile);
        assert_eq!(result_one, Ok(Some((0, mode_one))));
    }
}
