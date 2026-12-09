//! Metadata provider trait for reading and writing node metadata.

use alloc::vec::Vec;
pub use reth_db_api::models::{ImportRecovery, PipelineUnwind};
use reth_db_api::models::{SnapAttempt, StorageSettings, SNAP_ATTEMPT_VERSION};
use reth_storage_errors::provider::{ProviderError, ProviderResult};

/// Metadata keys.
pub mod keys {
    /// Storage configuration settings for this node.
    pub const STORAGE_SETTINGS: &str = "storage_settings";

    /// Presence means the downloader verified the Bodies checkpoint against the selected jars.
    /// Older downloads could checkpoint the snapshot tip even with its transactions present.
    pub const VERIFIED_SNAPSHOT_BODIES: &str = "verified_snapshot_bodies";

    /// A pipeline unwind that has not completed.
    pub const PIPELINE_UNWIND: &str = "pipeline_unwind";

    /// Pending validation of the retained prefix of a rejected file import.
    pub const IMPORT_VALID_PREFIX: &str = "import_valid_prefix";

    /// The snap synchronization attempt that owns downloaded state.
    pub const SNAP_ATTEMPT: &str = "snap_attempt";
}

/// Client trait for reading node metadata from the database.
#[auto_impl::auto_impl(&, Arc)]
pub trait MetadataProvider: Send {
    /// Get a metadata value by key
    fn get_metadata(&self, key: &str) -> ProviderResult<Option<Vec<u8>>>;

    /// Returns an interrupted pipeline unwind. Unreadable records must not be ignored because
    /// stage checkpoints may describe different versions of the state.
    fn pipeline_unwind(&self) -> ProviderResult<Option<PipelineUnwind>> {
        self.get_metadata(keys::PIPELINE_UNWIND)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(ProviderError::other))
            .transpose()
    }

    /// Returns the pending import, or an error if its durable record is unreadable.
    fn import_recovery(&self) -> ProviderResult<Option<ImportRecovery>> {
        self.get_metadata(keys::IMPORT_VALID_PREFIX)?
            .map(|bytes| serde_json::from_slice(&bytes).map_err(ProviderError::other))
            .transpose()
    }

    /// Get storage settings for this node.
    ///
    /// If the stored metadata can't be deserialized (e.g. the format changed),
    /// this returns `None` instead of an error so commands like `db clear` can
    /// still operate without requiring a compatible metadata schema.
    fn storage_settings(&self) -> ProviderResult<Option<StorageSettings>> {
        Ok(self
            .get_metadata(keys::STORAGE_SETTINGS)?
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()))
    }

    /// Returns the snap synchronization attempt that owns the downloaded state.
    ///
    /// Unlike [`Self::storage_settings`], an unreadable record is an error: its state is already
    /// in the canonical tables, so reporting it absent would let the node adopt it.
    fn snap_attempt(&self) -> ProviderResult<Option<SnapAttempt>> {
        let Some(bytes) = self.get_metadata(keys::SNAP_ATTEMPT)? else { return Ok(None) };

        // Read the version first, so a future build's record is reported as unsupported rather
        // than as a decode failure.
        let value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(ProviderError::other)?;
        let found = value.get("version").and_then(serde_json::Value::as_u64);
        if found != Some(SNAP_ATTEMPT_VERSION as u64) {
            return Err(ProviderError::UnsupportedSnapAttemptVersion {
                found,
                supported: SNAP_ATTEMPT_VERSION,
            })
        }

        serde_json::from_slice(&bytes).map(Some).map_err(ProviderError::other)
    }
}

/// Client trait for writing node metadata to the database.
pub trait MetadataWriter: Send {
    /// Write a metadata value
    fn write_metadata(&self, key: &str, value: Vec<u8>) -> ProviderResult<()>;

    /// Delete a metadata value.
    fn delete_metadata(&self, _key: &str) -> ProviderResult<()> {
        Err(ProviderError::UnsupportedProvider)
    }

    /// Records an unwind, or clears it after every selected stage has committed.
    fn write_pipeline_unwind(&self, unwind: Option<&PipelineUnwind>) -> ProviderResult<()> {
        match unwind {
            Some(unwind) => self.write_metadata(
                keys::PIPELINE_UNWIND,
                serde_json::to_vec(unwind).map_err(ProviderError::other)?,
            ),
            None => self.delete_metadata(keys::PIPELINE_UNWIND),
        }
    }

    /// Records the candidate prefix before starting its rewind or replay.
    fn write_import_recovery(&self, record: &ImportRecovery) -> ProviderResult<()> {
        self.write_metadata(
            keys::IMPORT_VALID_PREFIX,
            serde_json::to_vec(record).map_err(ProviderError::other)?,
        )
    }

    /// Write storage settings for this node
    ///
    /// Be sure to update provider factory cache with
    /// [`StorageSettingsCache::set_storage_settings_cache`].
    fn write_storage_settings(&self, settings: StorageSettings) -> ProviderResult<()> {
        self.write_metadata(
            keys::STORAGE_SETTINGS,
            serde_json::to_vec(&settings).map_err(ProviderError::other)?,
        )
    }

    /// Writes the snap synchronization attempt that owns the downloaded state.
    fn write_snap_attempt(&self, attempt: &SnapAttempt) -> ProviderResult<()> {
        self.write_metadata(
            keys::SNAP_ATTEMPT,
            serde_json::to_vec(attempt).map_err(ProviderError::other)?,
        )
    }
}

/// Trait for caching storage settings on a provider factory.
pub trait StorageSettingsCache: Send {
    /// Gets the cached storage settings.
    fn cached_storage_settings(&self) -> StorageSettings;

    /// Sets the storage settings of this `ProviderFactory`.
    ///
    /// IMPORTANT: It does not save settings in storage, that should be done by
    /// [`MetadataWriter::write_storage_settings`]
    fn set_storage_settings_cache(&self, settings: StorageSettings);
}

/// Trait for accessing the database directory path.
#[cfg(feature = "std")]
pub trait StoragePath: Send {
    /// Returns the path to the database directory (e.g. `<datadir>/db`).
    fn storage_path(&self) -> std::path::PathBuf;
}
