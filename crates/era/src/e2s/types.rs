//! Types to build e2store files
//! ie. with `.e2s` extension
//!
//! e2store file contains header and entry
//!
//! The [`Header`] is an 8-byte structure at the beginning of each record in the file
//!
//! An [`Entry`] is a complete record in the file, consisting of both a [`Header`] and its
//! associated data

use crate::e2s::error::E2sError;
use ssz_derive::{Decode, Encode};
use std::io::{self, Read, Write};

/// [`Version`] record: ['e', '2']
pub const VERSION: [u8; 2] = [0x65, 0x32];

/// Empty record
pub const EMPTY: [u8; 2] = [0x00, 0x00];

/// `SlotIndex` record: ['i', '2']
pub const SLOT_INDEX: [u8; 2] = [0x69, 0x32];

/// Header for TLV records in e2store files
#[derive(Debug, Clone, PartialEq, Eq, Encode, Decode)]
pub struct Header {
    /// Record type identifier
    pub header_type: [u8; 2],

    /// Length of data following the header
    pub length: u32,

    /// Reserved field, must be zero
    pub reserved: u16,
}

impl Header {
    /// Serialized size of a record header in bytes (`type` + `length` + `reserved`).
    pub const SIZE: usize = 8;

    /// Create a new header with the specified type and length
    pub const fn new(header_type: [u8; 2], length: u32) -> Self {
        Self { header_type, length, reserved: 0 }
    }

    /// Read header from a reader
    pub fn read<R: Read>(reader: &mut R) -> Result<Option<Self>, E2sError> {
        let mut header_bytes = [0u8; 8];
        match reader.read_exact(&mut header_bytes) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => return Err(e.into()),
        }

        let header: Self = match ssz::Decode::from_ssz_bytes(&header_bytes) {
            Ok(h) => h,
            Err(_) => return Err(E2sError::Ssz(String::from("Failed to decode SSZ header"))),
        };

        if header.reserved != 0 {
            return Err(E2sError::ReservedNotZero);
        }

        Ok(Some(header))
    }

    /// Writes the header to the given writer.
    pub fn write<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let encoded = ssz::Encode::as_ssz_bytes(self);
        writer.write_all(&encoded)
    }
}

/// The [`Version`] record must be the first record in an e2store file
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Version;

impl Version {
    /// Encode this record to the given writer
    pub fn encode<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let header = Header::new(VERSION, 0);
        header.write(writer)
    }
}

/// Complete record in an e2store file, consisting of a type, length, and associated data
#[derive(Debug, Clone)]
pub struct Entry {
    /// Record type identifier
    pub entry_type: [u8; 2],

    /// Data contained in the entry
    pub data: Vec<u8>,
}

impl Entry {
    /// Create a new entry
    pub const fn new(entry_type: [u8; 2], data: Vec<u8>) -> Self {
        Self { entry_type, data }
    }

    /// Total serialized size of this entry: its [`Header`] plus the payload.
    pub const fn size(&self) -> usize {
        Header::SIZE + self.data.len()
    }

    /// Read an entry from a reader
    pub fn read<R: Read>(reader: &mut R) -> Result<Option<Self>, E2sError> {
        // Read the header first
        let header = match Header::read(reader)? {
            Some(h) => h,
            None => return Ok(None),
        };

        // Read the data
        let mut data = vec![0u8; header.length as usize];
        match reader.read_exact(&mut data) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(E2sError::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF while reading entry data",
                )));
            }
            Err(e) => return Err(e.into()),
        }

        Ok(Some(Self { entry_type: header.header_type, data }))
    }

    /// Write the entry to [`Entry`] writer
    pub fn write<W: Write>(&self, writer: &mut W) -> io::Result<()> {
        let header = Header::new(self.entry_type, self.data.len() as u32);
        header.write(writer)?;
        writer.write_all(&self.data)
    }

    /// Check if this is a [`Version`] entry
    pub fn is_version(&self) -> bool {
        self.entry_type == VERSION
    }

    /// Check if this is a `SlotIndex` entry
    pub fn is_slot_index(&self) -> bool {
        self.entry_type == SLOT_INDEX
    }

    /// Ensure this entry carries the `expected` type id.
    ///
    /// `name` is the human-readable record name used in the error message.
    pub fn ensure_type(&self, expected: [u8; 2], name: &str) -> Result<(), E2sError> {
        if self.entry_type != expected {
            return Err(E2sError::Ssz(format!(
                "Invalid entry type for {name}: expected {:02x}{:02x}, got {:02x}{:02x}",
                expected[0], expected[1], self.entry_type[0], self.entry_type[1]
            )));
        }
        Ok(())
    }
}

/// Serialize and deserialize index entries with format:
/// `starting-number | offsets... | count`
pub trait IndexEntry: Sized {
    /// Get the entry type identifier for this index
    fn entry_type() -> [u8; 2];

    /// Create a new instance with starting number and offsets
    fn new(starting_number: u64, offsets: Vec<i64>) -> Self;

    /// Get the starting number - can be starting slot or block number for example
    fn starting_number(&self) -> u64;

    /// Get the offsets vector
    fn offsets(&self) -> &[i64];

    /// Convert to an [`Entry`] for storage in an e2store file
    /// Format: starting-number | offset1 | offset2 | ... | count
    fn to_entry(&self) -> Entry {
        let mut data = Vec::with_capacity(8 + self.offsets().len() * 8 + 8);

        // Add starting number
        data.extend_from_slice(&self.starting_number().to_le_bytes());

        // Add all offsets
        data.extend(self.offsets().iter().flat_map(|offset| offset.to_le_bytes()));

        // Encode count - 8 bytes again
        let count = self.offsets().len() as i64;
        data.extend_from_slice(&count.to_le_bytes());

        Entry::new(Self::entry_type(), data)
    }

    /// Create from an [`Entry`]
    fn from_entry(entry: &Entry) -> Result<Self, E2sError> {
        entry.ensure_type(Self::entry_type(), "index")?;

        if entry.data.len() < 16 {
            return Err(E2sError::Ssz(
                "Index entry too short: need at least 16 bytes for starting_number and count"
                    .to_string(),
            ));
        }

        // Derive the offset count from the entry length, not from the untrusted `count`, so a
        // crafted `count` can't overflow `* 8` and drive a huge `Vec::with_capacity`.
        let offsets_bytes = entry.data.len() - 16;
        if !offsets_bytes.is_multiple_of(8) {
            return Err(E2sError::Ssz(format!(
                "Index entry has incorrect length: {} is not 16 plus a multiple of 8",
                entry.data.len()
            )));
        }
        let count = offsets_bytes / 8;

        // The declared count must match the stored offsets exactly.
        let count_bytes = &entry.data[entry.data.len() - 8..];
        let declared_count = u64::from_le_bytes(
            count_bytes
                .try_into()
                .map_err(|_| E2sError::Ssz("Failed to read count bytes".to_string()))?,
        );
        if declared_count != count as u64 {
            return Err(E2sError::Ssz(format!(
                "Index entry has incorrect length: count {declared_count} does not match the \
                 {count} stored offsets"
            )));
        }

        // Extract starting number from first 8 bytes
        let starting_number = u64::from_le_bytes(
            entry.data[0..8]
                .try_into()
                .map_err(|_| E2sError::Ssz("Failed to read starting_number bytes".to_string()))?,
        );

        // Extract all offsets
        let mut offsets = Vec::with_capacity(count);
        for i in 0..count {
            let start = 8 + i * 8;
            let end = start + 8;
            let offset_bytes = &entry.data[start..end];
            let offset = i64::from_le_bytes(
                offset_bytes
                    .try_into()
                    .map_err(|_| E2sError::Ssz(format!("Failed to read offset {i} bytes")))?,
            );
            offsets.push(offset);
        }

        Ok(Self::new(starting_number, offsets))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{era::types::group::SlotIndex, era1::types::group::BlockIndex};

    fn index_data(starting_number: u64, offsets: &[i64], count: u64) -> Vec<u8> {
        let mut data = starting_number.to_le_bytes().to_vec();
        for offset in offsets {
            data.extend_from_slice(&offset.to_le_bytes());
        }
        data.extend_from_slice(&count.to_le_bytes());
        data
    }

    #[test]
    fn index_entry_rejects_count_that_overflows_the_length() {
        // `count * 8` wraps to 0 for 2^61, so the old length check accepted 16 bytes.
        for count in [1u64 << 61, u64::MAX] {
            let data = index_data(0, &[], count);
            assert!(BlockIndex::from_entry(&Entry::new(BlockIndex::entry_type(), data.clone()))
                .is_err());
            assert!(SlotIndex::from_entry(&Entry::new(SlotIndex::entry_type(), data)).is_err());
        }
    }

    #[test]
    fn index_entry_rejects_count_mismatch_and_misaligned_length() {
        let data = index_data(0, &[8, 16], 3);
        assert!(SlotIndex::from_entry(&Entry::new(SlotIndex::entry_type(), data)).is_err());

        let mut data = index_data(0, &[8], 1);
        data.insert(8, 0);
        assert!(SlotIndex::from_entry(&Entry::new(SlotIndex::entry_type(), data)).is_err());
    }

    #[test]
    fn index_entry_roundtrip() {
        let index = SlotIndex::new(8192, vec![8, -16, 24]);
        assert_eq!(SlotIndex::from_entry(&index.to_entry()).unwrap(), index);
        let empty = SlotIndex::new(0, vec![]);
        assert_eq!(SlotIndex::from_entry(&empty.to_entry()).unwrap(), empty);
    }
}
