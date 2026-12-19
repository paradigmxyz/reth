//! clap [`Args`] for storage configuration.

use clap::Args;
use reth_storage_api::StorageSettings;
use std::sync::OnceLock;

/// Global static storage defaults
static STORAGE_DEFAULTS: OnceLock<DefaultStorageValues> = OnceLock::new();

/// Default values for storage that can be customized
///
/// Global defaults can be set via [`DefaultStorageValues::try_init`].
#[derive(Debug, Clone)]
pub struct DefaultStorageValues {
    v2: bool,
    v3: bool,
}

impl DefaultStorageValues {
    /// Initialize the global storage defaults with this configuration
    pub fn try_init(self) -> Result<(), Self> {
        STORAGE_DEFAULTS.set(self)
    }

    /// Get a reference to the global storage defaults
    pub fn get_global() -> &'static Self {
        STORAGE_DEFAULTS.get_or_init(Self::default)
    }

    /// Set the default V2 storage layout flag
    pub const fn with_v2(mut self, v: bool) -> Self {
        self.v2 = v;
        self
    }

    /// Set the default V3 storage layout flag
    pub const fn with_v3(mut self, v: bool) -> Self {
        self.v3 = v;
        self
    }
}

impl Default for DefaultStorageValues {
    fn default() -> Self {
        Self { v2: true, v3: false }
    }
}

/// Parameters for storage configuration.
///
/// `--storage.v2` controls whether new databases use the hot/cold V2 storage layout.
/// Defaults to `true`.
///
/// `--storage.v3` controls whether new databases use the V3 (`evmdb`) storage layout.
/// Defaults to `false`.
///
/// Existing databases always use the settings persisted in their metadata.
#[derive(Debug, Args, PartialEq, Eq, Clone, Copy)]
#[command(next_help_heading = "Storage")]
pub struct StorageArgs {
    /// Enable V2 (hot/cold) storage layout for new databases.
    ///
    /// When set, new databases will be initialized with the V2 storage layout that
    /// separates hot and cold data. Existing databases always use the settings
    /// persisted in their metadata regardless of this flag.
    #[arg(
        long = "storage.v2",
        default_value_t = DefaultStorageValues::get_global().v2,
        num_args = 0..=1,
        default_missing_value = "true",
    )]
    pub v2: bool,

    /// Enable V3 (`evmdb`) storage layout for new databases.
    ///
    /// When set, new databases will be initialized with the V3 storage layout using `evmdb`
    /// for state and trie storage. Existing databases always use the settings persisted in
    /// their metadata regardless of this flag.
    #[arg(
        long = "storage.v3",
        default_value_t = DefaultStorageValues::get_global().v3,
        num_args = 0..=1,
        default_missing_value = "true",
    )]
    pub v3: bool,
}

impl StorageArgs {
    /// Converts CLI storage arguments into [`StorageSettings`].
    pub const fn storage_settings(&self) -> StorageSettings {
        if self.v3 {
            StorageSettings::v3()
        } else if self.v2 {
            StorageSettings::v2()
        } else {
            StorageSettings::v1()
        }
    }
}

impl Default for StorageArgs {
    fn default() -> Self {
        let defaults = DefaultStorageValues::get_global();
        Self { v2: defaults.v2, v3: defaults.v3 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// A helper type to parse Args more easily
    #[derive(Parser)]
    struct CommandParser<T: Args> {
        #[command(flatten)]
        args: T,
    }

    #[test]
    fn test_default_storage_args() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth"]).args;
        assert!(args.v2);
        assert!(!args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v2());
    }

    #[test]
    fn test_storage_v2_implicit_true() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth", "--storage.v2"]).args;
        assert!(args.v2);
        assert!(!args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v2());
    }

    #[test]
    fn test_storage_v2_explicit_true() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth", "--storage.v2=true"]).args;
        assert!(args.v2);
        assert!(!args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v2());
    }

    #[test]
    fn test_storage_v2_explicit_false() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth", "--storage.v2=false"]).args;
        assert!(!args.v2);
        assert!(!args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v1());
    }

    #[test]
    fn test_storage_v3_implicit_true() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth", "--storage.v3"]).args;
        assert!(args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v3());
    }

    #[test]
    fn test_storage_v3_explicit_true() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth", "--storage.v3=true"]).args;
        assert!(args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v3());
    }

    #[test]
    fn test_storage_v3_explicit_false() {
        let args = CommandParser::<StorageArgs>::parse_from(["reth", "--storage.v3=false"]).args;
        assert!(!args.v3);
        assert_eq!(args.storage_settings(), StorageSettings::v2());
    }
}
