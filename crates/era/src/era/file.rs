//! Represents a complete Era file
//!
//! The structure of an Era file follows the specification:
//! `Version | block* | era-state | other-entries* | slot-index(block)? | slot-index(state)`
//!
//! See also <https://github.com/eth-clients/e2store-format-specs/blob/main/formats/era.md>.

use crate::{
    common::file_ops::{EraFileFormat, StreamReader, StreamWriter},
    e2s::{
        error::E2sError,
        file::{E2StoreReader, E2StoreWriter},
        types::{Entry, IndexEntry, Version, SLOT_INDEX},
    },
    era::types::{
        consensus::{
            CompressedBeaconState, CompressedSignedBeaconBlock, COMPRESSED_BEACON_STATE,
            COMPRESSED_SIGNED_BEACON_BLOCK,
        },
        group::{EraGroup, EraId, SlotIndex},
    },
};
use std::io::{Read, Seek, Write};

/// Era file interface
#[derive(Debug)]
pub struct EraFile {
    /// Version record, must be the first record in the file
    pub version: Version,

    /// Main content group of the Era file
    pub group: EraGroup,

    /// File identifier
    pub id: EraId,
}

impl EraFileFormat for EraFile {
    type EraGroup = EraGroup;
    type Id = EraId;

    /// Create a new [`EraFile`]
    fn new(group: EraGroup, id: EraId) -> Self {
        Self { version: Version, group, id }
    }

    fn version(&self) -> &Version {
        &self.version
    }

    fn group(&self) -> &Self::EraGroup {
        &self.group
    }

    fn id(&self) -> &Self::Id {
        &self.id
    }
}

/// Reader for era files that builds on top of [`E2StoreReader`]
#[derive(Debug)]
pub struct EraReader<R: Read> {
    reader: E2StoreReader<R>,
}

/// An iterator of [`BeaconBlockIterator`] streaming from [`E2StoreReader`].
#[derive(Debug)]
pub struct BeaconBlockIterator<R: Read> {
    reader: E2StoreReader<R>,
    state: Option<CompressedBeaconState>,
    other_entries: Vec<Entry>,
    block_slot_index: Option<SlotIndex>,
    state_slot_index: Option<SlotIndex>,
}

impl<R: Read> BeaconBlockIterator<R> {
    fn new(reader: E2StoreReader<R>) -> Self {
        Self {
            reader,
            state: None,
            other_entries: Default::default(),
            block_slot_index: None,
            state_slot_index: None,
        }
    }
}

impl<R: Read + Seek> Iterator for BeaconBlockIterator<R> {
    type Item = Result<CompressedSignedBeaconBlock, E2sError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_result().transpose()
    }
}

impl<R: Read + Seek> BeaconBlockIterator<R> {
    fn next_result(&mut self) -> Result<Option<CompressedSignedBeaconBlock>, E2sError> {
        loop {
            let Some(entry) = self.reader.read_next_entry()? else {
                return Ok(None);
            };

            match entry.entry_type {
                COMPRESSED_SIGNED_BEACON_BLOCK => {
                    let block = CompressedSignedBeaconBlock::from_entry(&entry)?;
                    return Ok(Some(block));
                }
                COMPRESSED_BEACON_STATE => {
                    if self.state.is_some() {
                        return Err(E2sError::Ssz("Multiple state entries found".to_string()));
                    }
                    self.state = Some(CompressedBeaconState::from_entry(&entry)?);
                }
                SLOT_INDEX => {
                    let slot_index = SlotIndex::from_entry(&entry)?;
                    // Both slot indices follow the state: the last one is the state index and
                    // the one before it, absent in a genesis era, is the block index.
                    if self.block_slot_index.is_some() {
                        return Err(E2sError::Ssz("More than two slot index entries".to_string()));
                    }
                    self.block_slot_index = self.state_slot_index.replace(slot_index);
                }
                _ => {
                    self.other_entries.push(entry);
                }
            }
        }
    }
}

impl<R: Read + Seek> StreamReader<R> for EraReader<R> {
    type File = EraFile;
    type Iterator = BeaconBlockIterator<R>;

    /// Create a new [`EraReader`]
    fn new(reader: R) -> Self {
        Self { reader: E2StoreReader::new(reader) }
    }

    /// Returns an iterator of [`BeaconBlockIterator`] streaming from `reader`.
    fn iter(self) -> BeaconBlockIterator<R> {
        BeaconBlockIterator::new(self.reader)
    }

    fn read(self, network_name: String) -> Result<Self::File, E2sError> {
        self.read_and_assemble(network_name)
    }
}

impl<R: Read + Seek> EraReader<R> {
    /// Reads and parses an era file from the underlying reader, assembling all components
    /// into a complete [`EraFile`] with an [`EraId`] that includes the provided network name.
    pub fn read_and_assemble(mut self, network_name: String) -> Result<EraFile, E2sError> {
        // Validate version entry
        let _version_entry = match self.reader.read_version()? {
            Some(entry) if entry.is_version() => entry,
            Some(_) => return Err(E2sError::Ssz("First entry is not a Version entry".to_string())),
            None => return Err(E2sError::Ssz("Empty Era file".to_string())),
        };

        let mut iter = self.iter();
        let blocks = (&mut iter).collect::<Result<Vec<_>, _>>()?;

        let BeaconBlockIterator {
            state, other_entries, block_slot_index, state_slot_index, ..
        } = iter;

        let state =
            state.ok_or_else(|| E2sError::Ssz("Era file missing state entry".to_string()))?;

        let state_slot_index = state_slot_index
            .ok_or_else(|| E2sError::Ssz("Era file missing state slot index".to_string()))?;

        // Create appropriate `EraGroup`, genesis vs non-genesis
        let mut group = if let Some(block_index) = block_slot_index {
            EraGroup::with_block_index(blocks, state, block_index, state_slot_index)
        } else {
            EraGroup::new(blocks, state, state_slot_index)
        };

        // Add other entries
        for entry in other_entries {
            group.add_entry(entry);
        }

        // The state slot index identifies the era, the block index starts one era earlier.
        let id = EraId::new(network_name, group.state_slot_index.starting_slot, group.slot_count());

        Ok(EraFile::new(group, id))
    }
}

/// Writer for Era files that builds on top of [`E2StoreWriter`]
#[derive(Debug)]
pub struct EraWriter<W: Write> {
    writer: E2StoreWriter<W>,
    has_written_version: bool,
    has_written_state: bool,
    has_written_block_slot_index: bool,
    has_written_state_slot_index: bool,
}

impl<W: Write> StreamWriter<W> for EraWriter<W> {
    type File = EraFile;

    /// Create a new [`EraWriter`]
    fn new(writer: W) -> Self {
        Self {
            writer: E2StoreWriter::new(writer),
            has_written_version: false,
            has_written_state: false,
            has_written_block_slot_index: false,
            has_written_state_slot_index: false,
        }
    }

    /// Write the version entry
    fn write_version(&mut self) -> Result<(), E2sError> {
        if self.has_written_version {
            return Ok(());
        }

        self.writer.write_version()?;
        self.has_written_version = true;
        Ok(())
    }

    fn write_file(&mut self, file: &Self::File) -> Result<(), E2sError> {
        // Write version
        self.write_version()?;

        // Write all blocks
        for block in &file.group.blocks {
            self.write_beacon_block(block)?;
        }

        // Write state
        self.write_beacon_state(&file.group.era_state)?;

        // Write other entries
        for entry in &file.group.other_entries {
            self.writer.write_entry(entry)?;
        }

        // Write slot index
        if let Some(ref block_index) = file.group.slot_index {
            self.write_block_slot_index(block_index)?;
        }

        // Write state index
        self.write_state_slot_index(&file.group.state_slot_index)?;

        self.writer.flush()?;
        Ok(())
    }

    /// Flush any buffered data to the underlying writer
    fn flush(&mut self) -> Result<(), E2sError> {
        self.writer.flush()
    }
}

impl<W: Write> EraWriter<W> {
    /// Write beacon block
    pub fn write_beacon_block(
        &mut self,
        block: &CompressedSignedBeaconBlock,
    ) -> Result<(), E2sError> {
        self.ensure_version_written()?;

        // Ensure blocks are written before state/indices
        if self.has_written_state ||
            self.has_written_block_slot_index ||
            self.has_written_state_slot_index
        {
            return Err(E2sError::Ssz("Cannot write blocks after state or indices".to_string()));
        }

        let entry = block.to_entry();
        self.writer.write_entry(&entry)?;
        Ok(())
    }

    // Write beacon state
    fn write_beacon_state(&mut self, state: &CompressedBeaconState) -> Result<(), E2sError> {
        self.ensure_version_written()?;

        if self.has_written_state {
            return Err(E2sError::Ssz("State already written".to_string()));
        }

        let entry = state.to_entry();
        self.writer.write_entry(&entry)?;
        self.has_written_state = true;
        Ok(())
    }

    /// Write the block slot index
    pub fn write_block_slot_index(&mut self, slot_index: &SlotIndex) -> Result<(), E2sError> {
        self.ensure_version_written()?;

        if self.has_written_block_slot_index {
            return Err(E2sError::Ssz("Block slot index already written".to_string()));
        }

        let entry = slot_index.to_entry();
        self.writer.write_entry(&entry)?;
        self.has_written_block_slot_index = true;

        Ok(())
    }

    /// Write the state slot index
    pub fn write_state_slot_index(&mut self, slot_index: &SlotIndex) -> Result<(), E2sError> {
        self.ensure_version_written()?;

        if self.has_written_state_slot_index {
            return Err(E2sError::Ssz("State slot index already written".to_string()));
        }

        let entry = slot_index.to_entry();
        self.writer.write_entry(&entry)?;
        self.has_written_state_slot_index = true;

        Ok(())
    }

    /// Helper to ensure version is written before any data
    fn ensure_version_written(&mut self) -> Result<(), E2sError> {
        if !self.has_written_version {
            self.write_version()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        common::file_ops::EraFileId,
        e2s::types::IndexEntry,
        era::types::group::SLOTS_PER_HISTORICAL_ROOT,
        test_utils::{create_beacon_block, create_beacon_state},
    };
    use std::io::Cursor;
    use test_case::test_case;

    /// Builds the era whose state is at `state_slot`, a genesis era when it is 0.
    fn era_file(state_slot: u64) -> EraFile {
        let state = create_beacon_state(50);
        let state_index = SlotIndex::new(state_slot, vec![16]);
        let group = if state_slot == 0 {
            EraGroup::new(Vec::new(), state, state_index)
        } else {
            let mut offsets = vec![0; SLOTS_PER_HISTORICAL_ROOT as usize];
            offsets[0] = 8;
            offsets[1] = 30;
            let block_index = SlotIndex::new(state_slot - SLOTS_PER_HISTORICAL_ROOT, offsets);
            let blocks = vec![create_beacon_block(10), create_beacon_block(15)];
            EraGroup::with_block_index(blocks, state, block_index, state_index)
        };
        let slot_count = group.slot_count();
        EraFile::new(group, EraId::new("mainnet", state_slot, slot_count))
    }

    fn write_era(file: &EraFile) -> Vec<u8> {
        let mut buf = Vec::new();
        EraWriter::new(&mut buf).write_file(file).unwrap();
        buf
    }

    fn read_era(bytes: &[u8]) -> Result<EraFile, E2sError> {
        EraReader::new(Cursor::new(bytes)).read("mainnet".into())
    }

    #[test]
    fn read_keeps_block_slot_index() {
        let blocks = vec![create_beacon_block(10), create_beacon_block(15)];
        let block_index = SlotIndex::new(8192, vec![8, 30]);
        let state_index = SlotIndex::new(16384, vec![60]);
        let group = EraGroup::with_block_index(
            blocks,
            create_beacon_state(50),
            block_index.clone(),
            state_index.clone(),
        );
        let file = EraFile::new(group, EraId::new("mainnet", 16384, 2));

        let read = read_era(&write_era(&file)).unwrap();

        assert_eq!(read.group.slot_index, Some(block_index));
        assert_eq!(read.group.state_slot_index, state_index);
        assert_eq!(read.group.slot_range(), (8192, 2));
        assert_eq!(read.id, file.id);
    }

    #[test]
    fn read_genesis_has_no_block_slot_index() {
        let state_index = SlotIndex::new(0, vec![16]);
        let group = EraGroup::new(Vec::new(), create_beacon_state(50), state_index.clone());
        let file = EraFile::new(group, EraId::new("mainnet", 0, 0));

        let read = read_era(&write_era(&file)).unwrap();

        assert_eq!(read.group.slot_index, None);
        assert_eq!(read.group.state_slot_index, state_index);
        assert_eq!(read.group.slot_range(), (0, 0));
    }

    #[test_case(0, "mainnet-00000-00000000.era"; "genesis mainnet-00000")]
    #[test_case(8192, "mainnet-00001-00000000.era"; "first era mainnet-00001")]
    #[test_case(16384, "mainnet-00002-00000000.era"; "mainnet-00002")]
    #[test_case(6209536, "mainnet-00758-00000000.era"; "capella boundary mainnet-00758")]
    fn read_keeps_slot_indices_and_era(state_slot: u64, file_name: &str) {
        let file = era_file(state_slot);
        let bytes = write_era(&file);

        let read = read_era(&bytes).unwrap();

        assert_eq!(read.group.slot_index, file.group.slot_index);
        assert_eq!(read.group.state_slot_index, file.group.state_slot_index);
        assert_eq!(read.id.to_file_name(), file_name);
        assert_eq!(write_era(&read), bytes, "rewrite should be byte-identical");
    }

    #[test]
    fn read_rejects_third_slot_index() {
        let mut bytes = write_era(&era_file(SLOTS_PER_HISTORICAL_ROOT));
        SlotIndex::new(0, vec![8]).to_entry().write(&mut bytes).unwrap();

        assert!(read_era(&bytes).is_err());
    }
}
