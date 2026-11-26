//! An integration of `reth-trie` with `reth-db`.

#![cfg_attr(not(test), warn(unused_crate_dependencies))]

mod hashed_cursor;
mod prefix_set;
mod state;
mod trie_cursor;
mod verify;

pub use hashed_cursor::{
    DatabaseHashedAccountCursor, DatabaseHashedCursorFactory, DatabaseHashedStorageCursor,
};
pub use reth_db_api::tables::{
    MemcmpAccountsTrie, MemcmpStoragesTrie, PackedAccountsTrie, PackedStoragesTrie,
};
pub use state::{DatabaseHashedPostState, DatabaseStateRoot};
pub use trie_cursor::{
    DatabaseAccountTrieCursor, DatabaseStorageTrieCursor, DatabaseTrieCursorFactory,
    LegacyKeyAdapter, MemcmpKeyAdapter, PackedKeyAdapter, StorageTrieEntryLike, TrieKeyAdapter,
    TrieTableAdapter,
};
pub use verify::DatabaseVerifier;

/// Dispatches a trie operation using the correct [`TrieKeyAdapter`] based on storage settings.
///
/// The first argument must implement
/// [`StorageSettingsCache`](reth_storage_api::StorageSettingsCache). Inside the closure body, `$A`
/// is a type alias for either [`PackedKeyAdapter`] or [`LegacyKeyAdapter`].
///
/// # Example
///
/// ```ignore
/// reth_trie_db::with_adapter!(provider, |A| {
///     let factory = DatabaseTrieCursorFactory::<_, A>::new(tx);
///     // ...
/// })
/// ```
#[macro_export]
macro_rules! with_adapter {
    ($settings_provider:expr, |$A:ident| $body:expr) => {
        if $settings_provider.cached_storage_settings().is_v2() {
            {
                type $A = $crate::PackedKeyAdapter;
                $body
            }
        } else {
            {
                type $A = $crate::LegacyKeyAdapter;
                $body
            }
        }
    };
}
