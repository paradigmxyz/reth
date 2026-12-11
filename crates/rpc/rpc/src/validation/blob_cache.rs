//! Small cache of successfully validated builder-submission blobs.
//!
//! A blob versioned hash identifies its KZG commitment, not the blob bytes. EIP-7594 validation
//! verifies that the blob's cells and proofs match that commitment. This check is independent of
//! the block containing the blob, so a successful validation can be reused across submissions,
//! even if the original submission later fails a separate block check.
//!
//! Cache hits require an exact match of the blob, commitment, and all cell proofs. Every submission
//! still checks bundle lengths and derives versioned hashes in bundle order. Payload validation
//! then compares those hashes with the EIP-4844 transactions in the submitted block; the cache
//! only skips repeated KZG verification.

use super::ValidationApiError;
use alloy_eips::eip7594::{BlobTransactionSidecarEip7594, CELLS_PER_EXT_BLOB};
use alloy_primitives::B256;
use alloy_rpc_types_engine::BlobsBundleV2;
use parking_lot::Mutex;
use std::collections::VecDeque;

#[cfg(feature = "c-kzg")]
use alloy_consensus::EnvKzgSettings;

/// Maximum number of individual blobs retained across competing submissions.
const VALIDATED_BLOB_CACHE_CAPACITY: usize = 15;

/// Reuses KZG validation only for exact V2 blob sidecar matches.
#[derive(Debug, Default)]
pub(super) struct BlobValidationCache {
    /// Every entry contains exactly one validated blob.
    entries: Mutex<VecDeque<BlobTransactionSidecarEip7594>>,
}

impl BlobValidationCache {
    /// Validates a V2 bundle, verifying only blobs absent from the cache.
    pub(super) fn validate(&self, bundle: BlobsBundleV2) -> Result<Vec<B256>, ValidationApiError> {
        if bundle.blobs.len() != bundle.commitments.len() ||
            bundle.blobs.len().checked_mul(CELLS_PER_EXT_BLOB) != Some(bundle.proofs.len())
        {
            return Err(ValidationApiError::InvalidBlobsBundle)
        }
        if bundle.blobs.is_empty() {
            return Ok(Vec::new())
        }

        let versioned_hashes = bundle.versioned_hashes();
        let hits = {
            let entries = self.entries.lock();
            (0..bundle.blobs.len())
                .map(|index| {
                    let proofs = &bundle.proofs
                        [index * CELLS_PER_EXT_BLOB..(index + 1) * CELLS_PER_EXT_BLOB];
                    entries.iter().any(|cached| {
                        cached.commitments[0] == bundle.commitments[index] &&
                            cached.cell_proofs == proofs &&
                            cached.blobs[0] == bundle.blobs[index]
                    })
                })
                .collect::<Vec<_>>()
        };
        if hits.iter().all(|hit| *hit) {
            return Ok(versioned_hashes)
        }

        let (_, missing) = bundle
            .try_partition_blobs(|index, _, _, _| hits[index])
            .map_err(|_| ValidationApiError::InvalidBlobsBundle)?;
        let sidecar =
            missing.try_into_sidecar().map_err(|_| ValidationApiError::InvalidBlobsBundle)?;
        let missing_hashes = sidecar.versioned_hashes().collect::<Vec<_>>();
        validate_sidecar(&sidecar, &missing_hashes)?;

        for index in 0..sidecar.blobs.len() {
            let proofs =
                &sidecar.cell_proofs[index * CELLS_PER_EXT_BLOB..(index + 1) * CELLS_PER_EXT_BLOB];
            self.insert(BlobTransactionSidecarEip7594::new(
                vec![sidecar.blobs[index]],
                vec![sidecar.commitments[index]],
                proofs.to_vec(),
            ));
        }

        Ok(versioned_hashes)
    }

    fn insert(&self, sidecar: BlobTransactionSidecarEip7594) {
        let mut entries = self.entries.lock();
        if entries
            .iter()
            .any(|cached| cached.commitments == sidecar.commitments && cached == &sidecar)
        {
            return;
        }
        if entries.len() == VALIDATED_BLOB_CACHE_CAPACITY {
            entries.pop_front();
        }
        entries.push_back(sidecar);
    }
}

/// Checks the blobs against their commitments and cell proofs and the versioned hashes.
#[cfg(feature = "c-kzg")]
fn validate_sidecar(
    sidecar: &BlobTransactionSidecarEip7594,
    versioned_hashes: &[B256],
) -> Result<(), ValidationApiError> {
    Ok(sidecar.validate(versioned_hashes, EnvKzgSettings::default().get())?)
}

/// Blobs can't be checked without KZG, so any are rejected.
#[cfg(not(feature = "c-kzg"))]
const fn validate_sidecar(
    sidecar: &BlobTransactionSidecarEip7594,
    _versioned_hashes: &[B256],
) -> Result<(), ValidationApiError> {
    if sidecar.blobs.is_empty() {
        Ok(())
    } else {
        Err(ValidationApiError::InvalidBlobsBundle)
    }
}

#[cfg(all(test, feature = "c-kzg"))]
mod tests {
    use super::*;
    use alloy_consensus::{Blob, BlobTransactionSidecar, Bytes48, SidecarBuilder, SimpleCoder};
    use alloy_rpc_types_engine::BlobsBundleV1;

    fn valid_v1_bundle(data: &[u8]) -> BlobsBundleV1 {
        let mut builder = SidecarBuilder::<SimpleCoder>::new();
        builder.ingest(data);
        BlobsBundleV1::new([builder.build::<BlobTransactionSidecar>().unwrap()])
    }

    fn valid_v2_bundle(data: &[u8]) -> BlobsBundleV2 {
        valid_v1_bundle(data).try_into_v2().unwrap()
    }

    #[test]
    fn mixed_bundle_validates_only_missing_blobs() {
        let cache = BlobValidationCache::default();
        let mut bundle = valid_v2_bundle(b"first blob");
        let second = valid_v2_bundle(b"second blob");
        cache.validate(valid_v2_bundle(b"first blob")).unwrap();

        bundle.blobs.extend(second.blobs);
        bundle.commitments.extend(second.commitments);
        bundle.proofs.extend(second.proofs);
        assert_eq!(cache.validate(bundle.clone()).unwrap(), bundle.versioned_hashes());
        assert_eq!(cache.entries.lock().len(), 2);
    }

    #[test]
    fn v2_reuses_only_exact_validated_blobs() {
        let cache = BlobValidationCache::default();
        let hashes = valid_v2_bundle(b"peer das blob").versioned_hashes();

        assert_eq!(cache.validate(valid_v2_bundle(b"peer das blob")).unwrap(), hashes);
        assert_eq!(cache.validate(valid_v2_bundle(b"peer das blob")).unwrap(), hashes);
        assert_eq!(cache.entries.lock().len(), 1);

        let mut changed_blob = valid_v2_bundle(b"peer das blob");
        changed_blob.blobs[0].0[0] ^= 1;
        assert!(cache.validate(changed_blob).is_err());

        let mut changed_proof = valid_v2_bundle(b"peer das blob");
        changed_proof.proofs[0].0[0] ^= 1;
        assert!(cache.validate(changed_proof).is_err());
        assert_eq!(cache.entries.lock().len(), 1);
    }

    #[test]
    fn validates_uncached_blob_even_when_another_hits() {
        let cache = BlobValidationCache::default();
        let mut bundle = valid_v2_bundle(b"first blob");
        let mut second = valid_v2_bundle(b"second blob");
        cache.validate(valid_v2_bundle(b"first blob")).unwrap();

        second.proofs[0].0[0] ^= 1;
        bundle.blobs.extend(second.blobs);
        bundle.commitments.extend(second.commitments);
        bundle.proofs.extend(second.proofs);
        assert!(cache.validate(bundle).is_err());
        assert_eq!(cache.entries.lock().len(), 1);
    }

    #[test]
    fn rejects_incomplete_bundles_without_changing_cache() {
        let cache = BlobValidationCache::default();
        let mut v2 = BlobsBundleV2::empty();
        v2.blobs.push(Blob::default());
        v2.commitments.push(Bytes48::ZERO);
        v2.proofs = vec![Bytes48::ZERO; CELLS_PER_EXT_BLOB - 1];
        assert!(matches!(cache.validate(v2), Err(ValidationApiError::InvalidBlobsBundle)));
        assert!(cache.entries.lock().is_empty());
    }

    #[test]
    fn empty_bundle_still_checks_lengths() {
        let cache = BlobValidationCache::default();
        assert!(cache.validate(BlobsBundleV2::empty()).unwrap().is_empty());

        let mut malformed = BlobsBundleV2::empty();
        malformed.proofs.push(Bytes48::ZERO);
        assert!(matches!(cache.validate(malformed), Err(ValidationApiError::InvalidBlobsBundle)));
    }

    #[test]
    fn retains_only_fifteen_recent_blobs() {
        let cache = BlobValidationCache::default();
        let blob = Blob::default();
        for index in 0..=VALIDATED_BLOB_CACHE_CAPACITY {
            cache.insert(BlobTransactionSidecarEip7594::new(
                vec![blob],
                vec![Bytes48::repeat_byte(index as u8)],
                vec![Bytes48::ZERO; CELLS_PER_EXT_BLOB],
            ));
        }

        let entries = cache.entries.lock();
        assert_eq!(entries.len(), VALIDATED_BLOB_CACHE_CAPACITY);
        assert_eq!(entries.front().unwrap().commitments[0], Bytes48::repeat_byte(1));
    }
}
