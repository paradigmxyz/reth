use alloy_primitives::{keccak256, Address, B256, U256};
use reth_primitives_traits::Account;
use reth_storage_errors::db::DatabaseError;
use reth_trie_common::{bundle_state::BundleAccount, HashedPostState};

/// Implementation of hashed state cursor traits for the post state.
mod post_state;
pub use post_state::*;

/// Implementation of noop hashed state cursor.
pub mod noop;

/// Mock trie cursor implementations.
#[cfg(any(test, feature = "test-utils"))]
pub mod mock;

/// Metrics tracking hashed cursor implementations.
#[cfg(feature = "metrics")]
pub mod metrics;
#[cfg(feature = "metrics")]
pub use metrics::{HashedCursorMetrics, InstrumentedHashedCursor, InstrumentedHashedCursorFactory};

/// Uses the underlying factory directly when cursor metrics are disabled.
#[cfg(not(feature = "metrics"))]
pub type InstrumentedHashedCursorFactory<F> = F;

/// The factory trait for creating cursors over the hashed state.
#[auto_impl::auto_impl(&)]
pub trait HashedCursorFactory {
    /// The hashed account cursor type.
    type AccountCursor<'a>: HashedCursor<Value = Account>
    where
        Self: 'a;
    /// The hashed storage cursor type.
    type StorageCursor<'a>: HashedStorageCursor<Value = U256>
    where
        Self: 'a;

    /// Returns a cursor for iterating over all hashed accounts in the state.
    fn hashed_account_cursor(&self) -> Result<Self::AccountCursor<'_>, DatabaseError>;

    /// Returns a cursor for iterating over all hashed storage entries in the state.
    fn hashed_storage_cursor(
        &self,
        hashed_address: B256,
    ) -> Result<Self::StorageCursor<'_>, DatabaseError>;
}

/// The cursor for iterating over hashed entries.
#[auto_impl::auto_impl(&mut)]
pub trait HashedCursor {
    /// Value returned by the cursor.
    type Value: std::fmt::Debug;

    /// Seek an entry greater than or equal to the given key and position the cursor there.
    /// Returns the first entry with the key greater than or equal to the sought key.
    fn seek(&mut self, key: B256) -> Result<Option<(B256, Self::Value)>, DatabaseError>;

    /// Move the cursor to the next entry and return it.
    fn next(&mut self) -> Result<Option<(B256, Self::Value)>, DatabaseError>;

    /// Reset the cursor to its initial state.
    ///
    /// # Important
    ///
    /// After calling this method, the subsequent operation MUST be a [`HashedCursor::seek`] call.
    fn reset(&mut self);
}

/// The cursor for iterating over hashed storage entries.
#[auto_impl::auto_impl(&mut)]
pub trait HashedStorageCursor: HashedCursor {
    /// Returns `true` if the current hashed address has no storage entries.
    ///
    /// May be called immediately after [`Self::set_hashed_address`], without first seeking.
    /// This may change the cursor position; seek before iterating entries afterward.
    fn is_storage_empty(&mut self) -> Result<bool, DatabaseError>;

    /// Set the hashed address for the storage cursor.
    ///
    /// Call [`HashedCursor::seek`] before iterating entries with [`HashedCursor::next`].
    /// [`Self::is_storage_empty`] may be called before seeking.
    fn set_hashed_address(&mut self, hashed_address: B256);
}

/// Materializes storage deletions for destroyed accounts as explicit zero-valued slot updates.
///
/// Accounts absent from the bundle pre-state are skipped because they cannot have parent storage.
/// Final bundle values take precedence so that destroy-then-recreate transitions retain storage
/// written by the recreated account.
pub fn zero_destroyed_account_storage<'a>(
    cursor_factory: &impl HashedCursorFactory,
    accounts: impl IntoIterator<Item = (&'a Address, &'a BundleAccount)>,
    hashed_state: &mut HashedPostState,
) -> Result<(), DatabaseError> {
    let destroyed_accounts = accounts
        .into_iter()
        .filter(|(_, account)| account.was_destroyed() && account.original_info.is_some())
        .map(|(address, _)| keccak256(address));
    zero_account_storage(cursor_factory, destroyed_accounts, hashed_state)
}

/// Mark parent slots of the supplied hashed addresses as deleted, preserving any final values
/// already present in the post-state. The cursor must reflect the state before the transition.
pub fn zero_account_storage(
    cursor_factory: &impl HashedCursorFactory,
    hashed_addresses: impl IntoIterator<Item = B256>,
    hashed_state: &mut HashedPostState,
) -> Result<(), DatabaseError> {
    let mut hashed_addresses = hashed_addresses.into_iter();
    let Some(mut hashed_address) = hashed_addresses.next() else { return Ok(()) };
    let mut cursor = cursor_factory.hashed_storage_cursor(hashed_address)?;

    loop {
        if let Some((hashed_slot, _)) = cursor.seek(B256::ZERO)? {
            let storage = &mut hashed_state.storages.entry(hashed_address).or_default().storage;
            storage.entry(hashed_slot).or_insert(U256::ZERO);
            while let Some((hashed_slot, _)) = cursor.next()? {
                storage.entry(hashed_slot).or_insert(U256::ZERO);
            }
        }

        let Some(next_hashed_address) = hashed_addresses.next() else { break };
        hashed_address = next_hashed_address;
        cursor.set_hashed_address(hashed_address);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reth_trie_common::bundle_state::AccountStatus;

    #[test]
    fn zero_destroyed_storage_skips_new_accounts() {
        let address = Address::with_last_byte(1);
        let account = BundleAccount::new(None, None, Default::default(), AccountStatus::Destroyed);
        let mut hashed_state = HashedPostState::default();

        zero_destroyed_account_storage(
            &mock::MockHashedCursorFactory::default(),
            [(&address, &account)],
            &mut hashed_state,
        )
        .unwrap();

        assert!(hashed_state.storages.is_empty());
    }
}
