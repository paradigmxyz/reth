use alloy_genesis::Genesis;
use alloy_primitives::{keccak256, map::HashSet, B256};
use eyre::Context;
use itertools::Itertools;
use reth_chainspec::{ChainSpecProvider, EthChainSpec};
use reth_concurrency::sync::rayon::prelude::ParallelSliceMut;
use reth_db::tables;
use reth_db_api::{
    cursor::{DbCursorRO, DbDupCursorRO},
    transaction::DbTx,
};
use reth_libmdbx::{
    DatabaseFlags, Environment, EnvironmentFlags, Geometry, Mode, SyncMode, WriteFlags, RO,
};
use reth_provider::{
    DBProvider, ExecutionOutcome, ProviderError, StaticFileProviderFactory, StoragePath,
};
use reth_stages_api::StageError;
use reth_static_file_types::StaticFileSegment;
use reth_trie::bundle_state::{AccountRevert, RevertToSlot};
use std::path::Path;
use tracing::trace;

/// Separate MDBX environment for storing `keccak256(slot) → slot` preimage mappings.
///
/// Used during [`super::ExecutionStage`] for pre-Cancun selfdestruct handling where
/// the original storage slot keys must be recovered from their hashed representation.
///
/// Also usable by downstream state-dump importers (e.g. `op-reth init-state`) to seed
/// the database when state is imported from a snapshot rather than executed block-by-block.
///
/// The database is append-only and not unwound — duplicate inserts are silently skipped.
/// After Cancun (where `SELFDESTRUCT` no longer destroys storage) the database can be pruned.
#[derive(Debug)]
pub struct SlotPreimages {
    env: Environment,
}

impl SlotPreimages {
    /// Opens (or creates) the slot-preimage MDBX environment at the given directory `path`.
    ///
    /// Uses subdir mode (`no_sub_dir = false`), so MDBX creates `mdbx.dat` / `mdbx.lck`
    /// under the directory (e.g. `db/preimage/mdbx.dat`).
    pub fn open(path: &Path) -> eyre::Result<Self> {
        Self::open_with_genesis(path, None)
    }

    fn open_with_genesis(path: &Path, genesis: Option<&Genesis>) -> eyre::Result<Self> {
        // Slot hashes are 32 bytes, so this metadata key cannot collide with a preimage.
        const GENESIS_SEEDED: &[u8] = b"genesis-seeded";
        const GIGABYTE: usize = 1024 * 1024 * 1024;
        const TERABYTE: usize = GIGABYTE * 1024;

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

        // Seed the imported allocation before the first pre-Cancun wipe, including on upgrades
        // from databases that only recorded slots touched during execution.
        {
            let tx = env.begin_rw_txn()?;
            let db = tx.create_db(None, DatabaseFlags::empty())?;
            if let Some(genesis) = genesis &&
                tx.get::<[u8; 1]>(db.dbi(), GENESIS_SEEDED)?.is_none()
            {
                for storage in genesis.alloc.values().filter_map(|account| account.storage.as_ref())
                {
                    for slot in storage.keys() {
                        tx.put(db.dbi(), keccak256(slot), slot, WriteFlags::empty())?;
                    }
                }
                tx.put(db.dbi(), GENESIS_SEEDED, [1], WriteFlags::empty())?;
            }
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

/// Read-only handle for batch slot-preimage lookups within a single MDBX transaction.
#[derive(Debug)]
pub struct SlotPreimagesReader {
    tx: reth_libmdbx::Transaction<RO>,
    dbi: reth_libmdbx::ffi::MDBX_dbi,
}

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
pub(super) fn inject_plain_wipe_slots<P: DBProvider + ChainSpecProvider, R>(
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
    let preimages = SlotPreimages::open_with_genesis(
        slot_preimages_path,
        Some(provider.chain_spec().genesis()),
    )
    .map_err(fatal)?;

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

/// Rebuilds the preimage store from genesis and retained changesets, including slots a later
/// unwind could make live again. A snapshot may have introduced slots outside that history:
/// verify coverage of the current hashed state before allowing any stage to unwind.
pub(super) fn restore_for_unwind<P>(provider: &P, target: u64, tip: u64) -> Result<(), StageError>
where
    P: DBProvider + ChainSpecProvider + StaticFileProviderFactory + StoragePath,
{
    const SLOTS_PER_BATCH: usize = 8192;
    let files = provider.static_file_provider();
    // Changeset readers return empty rows for an absent jar. Every block being reverted must
    // actually be covered, including blocks whose changeset is empty.
    for segment in [StaticFileSegment::AccountChangeSets, StaticFileSegment::StorageChangeSets] {
        let mut block = tip;
        while block > target {
            let file = files.get_segment_provider_for_block(segment, block, None)?;
            let range = file
                .user_header()
                .block_range()
                .filter(|range| range.contains(block))
                .ok_or(ProviderError::MissingStaticFileBlock(segment, block))?;
            block = range.start().saturating_sub(1);
        }
    }
    let store = SlotPreimages::open_with_genesis(
        &provider.storage_path().join("preimage"),
        Some(provider.chain_spec().genesis()),
    )
    .map_err(fatal)?;
    if let Some(first) = files.get_lowest_range_start(StaticFileSegment::StorageChangeSets) {
        for chunk in &files.walk_storage_changeset_range(first..=tip).chunks(SLOTS_PER_BATCH) {
            let mut entries = chunk
                .map_ok(|(_, entry)| (keccak256(entry.key), entry.key))
                .collect::<Result<Vec<_>, _>>()?;
            entries.par_sort_unstable_by_key(|(hash, _)| *hash);
            store.insert_preimages(&entries).map_err(fatal)?;
        }
    }
    let reader = store.reader().map_err(fatal)?;
    let mut cursor = provider.tx_ref().cursor_dup_read::<tables::HashedStorages>()?;
    for row in cursor.walk(None)? {
        let (_, slot) = row?;
        if !reader.get(&slot.key).map_err(fatal)?.is_some_and(|key| keccak256(key) == slot.key) {
            return Err(fatal(format!(
                "missing pre-Cancun slot preimage for {} after restoring retained storage history",
                slot.key
            )))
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
