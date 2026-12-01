use alloy_primitives::{keccak256, map::HashSet, B256};
use eyre::Context;
use reth_concurrency::sync::rayon::prelude::ParallelSliceMut;
use reth_db::tables;
use reth_db_api::{
    cursor::{DbCursorRO, DbDupCursorRO},
    transaction::DbTx,
};
use reth_provider::{DBProvider, ExecutionOutcome};
use reth_stages_api::StageError;
use reth_trie::bundle_state::{AccountRevert, RevertToSlot};
use std::path::Path;
use tracing::trace;

#[cfg(all(feature = "fuzz", dst))]
use reth_db::{Database, DatabaseEnv};

#[cfg(not(all(feature = "fuzz", dst)))]
use reth_db::mdbx::{lock_native_format, DatabaseEnvKind};
#[cfg(not(all(feature = "fuzz", dst)))]
use reth_libmdbx::{
    DatabaseFlags, Environment, EnvironmentFlags, Geometry, Mode, SyncMode, WriteFlags, RO,
};

/// Separate database environment for storing `keccak256(slot) → slot` preimage mappings.
///
/// Used during [`super::ExecutionStage`] for pre-Cancun selfdestruct handling where
/// the original storage slot keys must be recovered from their hashed representation.
///
/// Also usable by downstream state-dump importers (e.g. `op-reth init-state`) to seed
/// the database when state is imported from a snapshot rather than executed block-by-block.
///
/// The database is append-only and not unwound — duplicate inserts are silently skipped.
/// After Cancun (where `SELFDESTRUCT` no longer destroys storage) the database can be pruned.
/// With both `fuzz` and `--cfg dst`, this store uses the selected disk-backed database rather
/// than opening a native MDBX environment.
#[derive(Debug)]
pub struct SlotPreimages {
    #[cfg(not(all(feature = "fuzz", dst)))]
    env: Environment,
    #[cfg(all(feature = "fuzz", dst))]
    env: DatabaseEnv,
}

#[cfg(not(all(feature = "fuzz", dst)))]
impl SlotPreimages {
    /// Opens (or creates) the slot-preimage MDBX environment at the given directory `path`.
    ///
    /// Uses subdir mode (`no_sub_dir = false`), so MDBX creates `mdbx.dat` / `mdbx.lck`
    /// under the directory (e.g. `db/preimage/mdbx.dat`).
    pub fn open(path: &Path) -> eyre::Result<Self> {
        const GIGABYTE: usize = 1024 * 1024 * 1024;
        const TERABYTE: usize = GIGABYTE * 1024;

        let _format_lock = lock_native_format(path, DatabaseEnvKind::RW)?;

        let mut builder = Environment::builder();
        builder.set_max_dbs(1);
        let os_page_size = page_size::get().clamp(4096, 0x10000);
        builder.set_geometry(Geometry {
            size: Some(0..(8 * TERABYTE)),
            growth_step: Some(4 * GIGABYTE as isize),
            shrink_threshold: Some(0),
            page_size: Some(reth_libmdbx::PageSize::Set(os_page_size)),
        });
        builder.write_map();
        builder.set_flags(EnvironmentFlags {
            no_sub_dir: false,
            no_rdahead: true,
            mode: Mode::ReadWrite { sync_mode: SyncMode::Durable },
            ..Default::default()
        });

        let env = builder.open(path).wrap_err_with(|| {
            format!("failed to open slot-preimage MDBX env at {}", path.display())
        })?;

        // Ensure the unnamed default DB exists.
        {
            let tx = env.begin_rw_txn()?;
            let _db = tx.create_db(None, DatabaseFlags::empty())?;
            tx.commit()?;
        }

        trace!(target: "stages::slot_preimages", ?path, "Opened slot-preimage store");

        Ok(Self { env })
    }

    /// Batch-insert `hashed_slot → plain_slot` preimage entries.
    ///
    /// Entries should be pre-sorted by key for optimal insert performance.
    /// Unsorted entries are still inserted correctly but will be slower due to
    /// loss of btree cursor locality.
    /// Existing keys are silently skipped.
    pub fn insert_preimages(&self, entries: &[(B256, B256)]) -> eyre::Result<()> {
        let tx = self.env.begin_rw_txn()?;
        let db = tx.open_db(None)?;
        let mut cursor = tx.cursor(db.dbi())?;

        for (hashed_slot, plain_slot) in entries {
            if cursor.set_key::<[u8; 32], [u8; 32]>(hashed_slot.as_slice())?.is_some() {
                continue;
            }
            cursor.put(hashed_slot.as_slice(), plain_slot.as_slice(), WriteFlags::empty())?;
        }

        tx.commit()?;

        trace!(target: "stages::slot_preimages", count = entries.len(), "Inserted slot preimages");

        Ok(())
    }

    /// Opens a read-only transaction for batch lookups.
    ///
    /// Reuse the returned [`SlotPreimagesReader`] for multiple `get` calls to avoid
    /// the overhead of opening a new RO transaction per lookup.
    pub fn reader(&self) -> eyre::Result<SlotPreimagesReader> {
        let tx = self.env.begin_ro_txn()?;
        let dbi = tx.open_db(None)?.dbi();
        Ok(SlotPreimagesReader { tx, dbi })
    }
}

/// Read-only handle for batch slot-preimage lookups within a single database transaction.
#[derive(Debug)]
pub struct SlotPreimagesReader {
    #[cfg(not(all(feature = "fuzz", dst)))]
    tx: reth_libmdbx::Transaction<RO>,
    #[cfg(not(all(feature = "fuzz", dst)))]
    dbi: reth_libmdbx::ffi::MDBX_dbi,
    #[cfg(all(feature = "fuzz", dst))]
    tx: <DatabaseEnv as Database>::TX,
}

#[cfg(not(all(feature = "fuzz", dst)))]
impl SlotPreimagesReader {
    /// Point-lookup of a slot preimage by its keccak256 hash.
    pub fn get(&self, hashed_slot: &B256) -> eyre::Result<Option<B256>> {
        let result: Option<[u8; 32]> = self.tx.get(self.dbi, hashed_slot.as_ref())?;
        Ok(result.map(B256::from))
    }
}

/// Collects `keccak256(slot) → slot` preimage entries from the bundle state and stores
/// them in the auxiliary preimage database, then rewrites wipe reverts for self-destructed
/// accounts to use plain slot keys instead of relying on the hashed-storage DB walk.
///
/// This eliminates the need for the changeset writer to read from `HashedStorages` during
/// storage wipes, keeping all changeset keys in plain format.
pub(super) fn inject_plain_wipe_slots<P: DBProvider, R>(
    slot_preimages_path: &Path,
    provider: &P,
    state: &mut ExecutionOutcome<R>,
) -> Result<(), StageError> {
    // Collect preimage entries from bundle state and reverts.
    // StorageKey in revm is U256, representing a plain EVM slot index.
    let mut preimage_entries = Vec::new();
    let mut seen_hashes = HashSet::new();
    for account in state.bundle.state().values() {
        for &slot_key in account.storage.keys() {
            let plain = B256::from(slot_key);
            let hashed = keccak256(plain);
            if seen_hashes.insert(hashed) {
                preimage_entries.push((hashed, plain));
            }
        }
    }
    for block_reverts in state.bundle.reverts.iter() {
        for (_, revert) in block_reverts {
            for &slot_key in revert.storage.keys() {
                let plain = B256::from(slot_key);
                let hashed = keccak256(plain);
                if seen_hashes.insert(hashed) {
                    preimage_entries.push((hashed, plain));
                }
            }
        }
    }

    // Pre-sort entries by hash key for optimal MDBX insert performance.
    preimage_entries.par_sort_unstable_by_key(|(hash, _)| *hash);

    // Lazily open the preimage store and insert entries.
    let preimages = SlotPreimages::open(slot_preimages_path).map_err(fatal)?;

    if !preimage_entries.is_empty() {
        preimages.insert_preimages(&preimage_entries).map_err(fatal)?;
    }

    // Find all wipe reverts (self-destructed accounts) and inject plain slot keys.

    // Open a single RO transaction for all preimage lookups in this batch.
    let reader = preimages.reader().map_err(fatal)?;

    for block_reverts in state.bundle.reverts.iter_mut() {
        for (address, revert) in block_reverts.iter_mut() {
            if !revert.wipe_storage {
                continue;
            }

            // Walk all hashed storage slots for this account in the DB and look up
            // their plain-key preimages.
            let addr = *address;
            let hashed_address = keccak256(addr);
            let mut cursor = provider.tx_ref().cursor_dup_read::<tables::HashedStorages>()?;

            if let Some((_, entry)) = cursor.seek_exact(hashed_address)? {
                inject_preimage_entry(&reader, revert, addr, entry.key, entry.value)?;
                while let Some(entry) = cursor.next_dup_val()? {
                    inject_preimage_entry(&reader, revert, addr, entry.key, entry.value)?;
                }
            }
        }
    }

    Ok(())
}

/// Looks up the plain-key preimage for a single hashed storage slot and inserts it
/// into the account revert if not already present.
fn inject_preimage_entry(
    reader: &SlotPreimagesReader,
    revert: &mut AccountRevert,
    address: alloy_primitives::Address,
    hashed_slot: B256,
    value: alloy_primitives::U256,
) -> Result<(), StageError> {
    let plain_slot = reader.get(&hashed_slot).map_err(fatal)?.ok_or_else(|| {
        fatal(eyre::eyre!("missing slot preimage for {hashed_slot:?} (addr={address:?})"))
    })?;

    // Convert B256 plain slot to U256 StorageKey for the revert map.
    let plain_key = alloy_primitives::U256::from_be_bytes(plain_slot.0);
    // When a contract is selfdestructed and then re-created at the same address via
    // CREATE2 in the same block, revm treats the new contract as fresh and never reads
    // the slot's original DB value. Slots touched by the new contract are marked as
    // `Destroyed` instead of `Some(previous_value)`. We must overwrite these with the
    // actual DB value here, otherwise `to_previous_value()` resolves them to zero.
    revert
        .storage
        .entry(plain_key)
        .and_modify(|slot| {
            if matches!(slot, RevertToSlot::Destroyed) {
                *slot = RevertToSlot::Some(value);
            }
        })
        .or_insert(RevertToSlot::Some(value));
    Ok(())
}

#[inline]
fn fatal<E>(err: E) -> StageError
where
    E: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    StageError::Fatal(err.into())
}

#[cfg(all(feature = "fuzz", dst))]
mod selected {
    use super::*;
    use reth_db::{create_db, mdbx::DatabaseArguments, TableSet};
    use reth_db_api::{
        table::{Table, TableInfo},
        transaction::DbTxMut,
    };

    #[derive(Debug)]
    struct Preimages;

    impl Table for Preimages {
        const NAME: &'static str = "SlotPreimages";
        const DUPSORT: bool = false;
        type Key = B256;
        type Value = B256;
    }

    impl TableInfo for Preimages {
        fn name(&self) -> &'static str {
            Self::NAME
        }

        fn is_dupsort(&self) -> bool {
            Self::DUPSORT
        }
    }

    impl TableSet for Preimages {
        fn tables() -> Box<dyn Iterator<Item = Box<dyn TableInfo>>> {
            Box::new(std::iter::once(Box::new(Self) as Box<dyn TableInfo>))
        }
    }

    impl SlotPreimages {
        /// Opens or creates a selected-backend slot-preimage store at `path`.
        pub fn open(path: &Path) -> eyre::Result<Self> {
            let mut env = create_db(path, DatabaseArguments::default()).wrap_err_with(|| {
                format!("failed to open slot-preimage store at {}", path.display())
            })?;
            env.create_and_track_tables_for::<Preimages>()?;
            trace!(target: "stages::slot_preimages", ?path, "Opened slot-preimage store");
            Ok(Self { env })
        }

        /// Durably inserts preimages, preserving the first value for every existing key.
        pub fn insert_preimages(&self, entries: &[(B256, B256)]) -> eyre::Result<()> {
            let tx = self.env.tx_mut()?;
            for (hashed_slot, plain_slot) in entries {
                if tx.get::<Preimages>(*hashed_slot)?.is_none() {
                    tx.put::<Preimages>(*hashed_slot, *plain_slot)?;
                }
            }
            tx.commit_durable()?;
            trace!(target: "stages::slot_preimages", count = entries.len(), "Inserted slot preimages");
            Ok(())
        }

        /// Pins a read-only snapshot for batch slot-preimage lookups.
        pub fn reader(&self) -> eyre::Result<SlotPreimagesReader> {
            Ok(SlotPreimagesReader { tx: self.env.tx()? })
        }
    }

    impl SlotPreimagesReader {
        /// Looks up a slot preimage in this reader's pinned snapshot.
        pub fn get(&self, hashed_slot: &B256) -> eyre::Result<Option<B256>> {
            Ok(self.tx.get::<Preimages>(*hashed_slot)?)
        }
    }
}
