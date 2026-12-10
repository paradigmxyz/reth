use alloy_consensus::BlobTransactionSidecar;
use alloy_eips::eip7594::BlobTransactionSidecarEip7594;

#[cfg(feature = "c-kzg")]
use alloy_consensus::EnvKzgSettings;
#[cfg(feature = "c-kzg")]
use tokio::sync::Semaphore;

// We allow up to 5 concurrent conversions to avoid excessive memory usage.
#[cfg(feature = "c-kzg")]
static SEMAPHORE: Semaphore = Semaphore::const_new(5);

/// A simple semaphore-based blob sidecar converter.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct BlobSidecarConverter;

impl BlobSidecarConverter {
    /// Creates a new blob sidecar converter.
    pub const fn new() -> Self {
        Self
    }

    /// Converts the blob sidecar to the EIP-7594 format.
    #[cfg(feature = "c-kzg")]
    pub async fn convert(
        &self,
        sidecar: BlobTransactionSidecar,
    ) -> Option<BlobTransactionSidecarEip7594> {
        let permit = SEMAPHORE.acquire().await.ok()?;
        reth_tasks::spawn_blocking(move || {
            let _permit = permit;
            sidecar.try_into_7594(EnvKzgSettings::Default.get())
        })
        .await
        .ok()?
        .ok()
    }

    /// Converts the blob sidecar to the EIP-7594 format.
    ///
    /// Computing cell proofs needs KZG, so this always returns `None` without it.
    #[cfg(not(feature = "c-kzg"))]
    pub async fn convert(
        &self,
        _sidecar: BlobTransactionSidecar,
    ) -> Option<BlobTransactionSidecarEip7594> {
        None
    }
}
