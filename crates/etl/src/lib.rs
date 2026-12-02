//! ETL data collector.
//!
//! This crate is useful for dumping unsorted data into temporary files and iterating on their
//! sorted representation later on.
//!
//! This has multiple uses, such as optimizing database inserts (for Btree based databases) and
//! memory management (as it moves the buffer to disk instead of memory).

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use reth_concurrency::sync::rayon::prelude::*;
use reth_db_api::table::{Compress, Encode, Key, Value};
use std::{
    cmp::Ordering,
    collections::{binary_heap::PeekMut, BinaryHeap},
    io::{self, BufReader, BufWriter, Read, Seek, Write},
    marker::PhantomData,
    path::{Path, PathBuf},
    slice,
};
use tempfile::{NamedTempFile, TempDir};

#[cfg(target_arch = "x86_64")]
use std::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};

/// Capacity of the write buffer used when spilling a sorted run to an ETL file.
const WRITE_BUFFER_CAPACITY: usize = 1024 * 1024;

/// Read buffer capacity shared by all ETL files while they are merged.
const MERGE_READ_BUFFER_CAPACITY: usize = 8 * 1024 * 1024;

/// Bounds of the read buffer capacity of a single ETL file.
const READ_BUFFER_CAPACITY_RANGE: (usize, usize) = (8 * 1024, 1024 * 1024);

/// How many entries ahead to prefetch when reading entries in sorted order, which visits the arena
/// at random.
const PREFETCH_DISTANCE: usize = 16;

/// An ETL (extract, transform, load) data collector.
///
/// Data is pushed (extract) to the collector which internally flushes the data in a sorted
/// (transform) manner to files of some specified capacity. the data can later be iterated over
/// (load) in a sorted manner.
///
/// Used mainly to insert data into `MDBX` in a sorted manner. This is important because performance
/// and storage space degrades greatly if the data is inserted unsorted (eg. tables with hashes as
/// keys.) as opposed to append & sorted insert. Some benchmarks can be found [here](https://github.com/paradigmxyz/reth/pull/1130#issuecomment-1418642755).
#[derive(Debug)]
pub struct Collector<K, V>
where
    K: Encode + Ord,
    V: Compress,
{
    /// Parent directory where to create ETL files
    parent_dir: Option<PathBuf>,
    /// Directory for temporary file storage
    dir: Option<TempDir>,
    /// Collection of temporary ETL files
    files: Vec<EtlFile>,
    /// Maximum buffer capacity in bytes, triggers flush when reached
    buffer_capacity_bytes: usize,
    /// Encoded keys and compressed values of the in-memory entries, stored back to back.
    ///
    /// Its length is the current buffer size in bytes.
    arena: Vec<u8>,
    /// In-memory entries, pointing into `arena`.
    entries: Vec<Entry>,
    /// Reusable buffer that values are compressed into before they are copied to `arena`.
    value_buf: Vec<u8>,
    /// Total number of elements in the collector, including all files
    len: usize,
    /// The key and value types, which are only stored encoded.
    _marker: PhantomData<(K, V)>,
}

impl<K, V> Collector<K, V>
where
    K: Key,
    V: Value,
{
    /// Create a new collector with some capacity.
    ///
    /// Once the capacity (in bytes) is reached, the data is sorted and flushed to disk.
    pub const fn new(buffer_capacity_bytes: usize, parent_dir: Option<PathBuf>) -> Self {
        Self {
            parent_dir,
            dir: None,
            files: Vec::new(),
            buffer_capacity_bytes,
            arena: Vec::new(),
            entries: Vec::new(),
            value_buf: Vec::new(),
            len: 0,
            _marker: PhantomData,
        }
    }

    /// Returns number of elements currently in the collector.
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if there are currently no elements in the collector.
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Clears the collector, removing all data, including the temporary directory.
    pub fn clear(&mut self) {
        self.dir = None;
        // Clear vectors and free the allocated memory
        self.files = Vec::new();
        self.arena = Vec::new();
        self.entries = Vec::new();
        self.value_buf = Vec::new();
        self.len = 0;
    }

    /// Insert an entry into the collector.
    pub fn insert(&mut self, key: K, value: V) -> io::Result<()> {
        self.insert_encoded(key.encode().as_ref(), value)
    }

    /// Insert an entry whose key is already encoded, such as a key concatenated from several
    /// hashes, without allocating it.
    ///
    /// `key` must be what [`Encode::encode`] returns for a key of type `K`.
    pub fn insert_encoded(&mut self, key: &[u8], value: V) -> io::Result<()> {
        let offset = self.arena.len();
        self.arena.extend_from_slice(key);
        let value_len = if let Some(value) = value.uncompressable_ref() {
            self.arena.extend_from_slice(value);
            value.len()
        } else {
            self.value_buf.clear();
            value.compress_to_buf(&mut self.value_buf);
            self.arena.extend_from_slice(&self.value_buf);
            self.value_buf.len()
        };
        self.entries.push(Entry {
            key_prefix: key_prefix(key),
            offset,
            key_len: key.len(),
            value_len,
        });
        if self.arena.len() > self.buffer_capacity_bytes {
            self.flush()?;
        }
        self.len += 1;

        Ok(())
    }

    /// Returns a reference to the temporary directory used by the collector. If the directory
    /// doesn't exist, it will be created.
    fn dir(&mut self) -> io::Result<&TempDir> {
        if self.dir.is_none() {
            self.dir = match &self.parent_dir {
                Some(dir) => {
                    if !dir.exists() {
                        std::fs::create_dir_all(dir)?;
                    }
                    Some(TempDir::new_in(dir)?)
                }
                None => Some(TempDir::new()?),
            };
        }
        Ok(self.dir.as_ref().unwrap())
    }

    fn flush(&mut self) -> io::Result<()> {
        sort_entries(&self.arena, &mut self.entries, 0);

        let path = self.dir()?.path().to_path_buf();
        self.files.push(EtlFile::new(path.as_path(), &self.arena, &self.entries)?);
        self.arena.clear();
        self.entries.clear();

        Ok(())
    }

    /// Returns an iterator over the collector data.
    ///
    /// The items of the iterator are sorted across all underlying files and the in-memory buffer,
    /// which stays in memory instead of being flushed to disk. Items with equal keys are returned
    /// in insertion order. Each call iterates over all items from the start.
    ///
    /// # Note
    ///
    /// The keys and values have been pre-encoded, meaning they *SHOULD NOT* be encoded or
    /// compressed again.
    pub fn iter(&mut self) -> std::io::Result<EtlIter<'_>> {
        let mut runs = self.sorted_runs()?;
        let heap = merge_heap(&mut runs)?;
        Ok(EtlIter { heap, runs })
    }

    /// Calls `f` with the key and value of every entry, in the order of [`Self::iter`], and
    /// returns the first error.
    ///
    /// Unlike [`Self::iter`], it doesn't allocate for every entry: the keys and values are
    /// borrowed from the in-memory buffer, or from buffers that are reused for every entry read
    /// from a file. Each call iterates over all items from the start.
    ///
    /// # Note
    ///
    /// The keys and values have been pre-encoded, meaning they *SHOULD NOT* be encoded or
    /// compressed again.
    pub fn for_each_sorted<E: From<io::Error>>(
        &mut self,
        mut f: impl FnMut(&[u8], &[u8]) -> Result<(), E>,
    ) -> Result<(), E> {
        if self.files.is_empty() {
            // Nothing was flushed, so the in-memory buffer is the only sorted run.
            sort_entries(&self.arena, &mut self.entries, 0);
            for (index, entry) in self.entries.iter().enumerate() {
                if let Some(ahead) = self.entries.get(index + PREFETCH_DISTANCE) {
                    prefetch(&self.arena, ahead);
                }
                let (key, value) = entry.key_value(&self.arena).split_at(entry.key_len);
                f(key, value)?;
            }
            return Ok(())
        }

        let mut runs = self.sorted_runs()?;
        let mut heap = merge_heap(&mut runs)?;
        while let Some(mut top) = heap.peek_mut() {
            f(&top.entry.0, &top.entry.1)?;
            // Read the next entry of the same run into the buffers of the entry that was just
            // returned, which sifts it down once.
            let run = top.run;
            if runs[run].read_next_into(&mut top.entry)? {
                top.key_prefix = key_prefix(&top.entry.0);
            } else {
                PeekMut::pop(top);
            }
        }
        Ok(())
    }

    /// Sorts the in-memory buffer and returns the sorted runs to merge: the files in the order
    /// they were flushed, then the in-memory buffer.
    fn sorted_runs(&mut self) -> io::Result<Vec<SortedRun<'_>>> {
        sort_entries(&self.arena, &mut self.entries, 0);

        let (min_capacity, max_capacity) = READ_BUFFER_CAPACITY_RANGE;
        let read_capacity = (MERGE_READ_BUFFER_CAPACITY / self.files.len().max(1))
            .clamp(min_capacity, max_capacity);

        // Runs are ordered by insertion: files in the order they were flushed, then the
        // in-memory buffer.
        let mut runs = Vec::with_capacity(self.files.len() + 1);
        for file in &mut self.files {
            file.file.rewind()?;
            runs.push(SortedRun::File {
                reader: BufReader::with_capacity(read_capacity, &mut file.file),
                remaining: file.len,
            });
        }
        runs.push(SortedRun::Memory { arena: &self.arena, entries: self.entries.iter() });
        Ok(runs)
    }
}

/// Returns a merge heap holding the first entry of each of `runs`.
fn merge_heap(runs: &mut [SortedRun<'_>]) -> io::Result<BinaryHeap<HeapEntry>> {
    let mut heap = BinaryHeap::with_capacity(runs.len());
    for (run, sorted_run) in runs.iter_mut().enumerate() {
        if let Some(entry) = sorted_run.read_next()? {
            heap.push(HeapEntry::new(entry, run));
        }
    }
    Ok(heap)
}

/// `EtlIter` is an iterator for traversing through sorted key-value pairs in a collection of ETL
/// files and the in-memory buffer of a [`Collector`]. Keys are encoded and values are compressed.
///
/// This iterator returns each key-value pair in ascending order based on the key, and pairs with
/// equal keys in insertion order. It merges the sorted runs with a binary heap holding the next
/// entry of each run.
#[derive(Debug)]
pub struct EtlIter<'a> {
    /// Heap managing the next items to be iterated.
    heap: BinaryHeap<HeapEntry>,
    /// Sorted runs being merged.
    runs: Vec<SortedRun<'a>>,
}

impl EtlIter<'_> {
    /// Peeks into the next element
    pub fn peek(&self) -> Option<&(Vec<u8>, Vec<u8>)> {
        self.heap.peek().map(|top| &top.entry)
    }
}

impl Iterator for EtlIter<'_> {
    type Item = std::io::Result<(Vec<u8>, Vec<u8>)>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut top = self.heap.peek_mut()?;

        // Replace the next sorted entry with the next entry from the same run, which sifts it down
        // once instead of popping it and pushing its successor.
        match self.runs[top.run].read_next() {
            Ok(Some(next)) => {
                let run = top.run;
                Some(Ok(std::mem::replace(&mut *top, HeapEntry::new(next, run)).entry))
            }
            Ok(None) => Some(Ok(PeekMut::pop(top).entry)),
            Err(err) => {
                PeekMut::pop(top);
                Some(Err(err))
            }
        }
    }
}

/// An in-memory entry of the [`Collector`].
#[derive(Clone, Copy, Debug)]
struct Entry {
    /// The first 8 bytes of the key, see [`key_prefix`].
    key_prefix: u64,
    /// Offset of the key in the arena, immediately followed by the value.
    ///
    /// Increases with insertion order.
    offset: usize,
    /// Length of the key in bytes.
    key_len: usize,
    /// Length of the value in bytes.
    value_len: usize,
}

impl Entry {
    /// Returns the key and the value of the entry, stored back to back in `arena`.
    fn key_value<'a>(&self, arena: &'a [u8]) -> &'a [u8] {
        &arena[self.offset..self.offset + self.key_len + self.value_len]
    }

    /// Returns the key of the entry.
    fn key<'a>(&self, arena: &'a [u8]) -> &'a [u8] {
        &arena[self.offset..self.offset + self.key_len]
    }
}

/// Sorts `entries` by key, and entries with equal keys by insertion order.
///
/// The key prefixes of the entries must hold the 8 key bytes starting at `depth`, and the keys
/// must be equal before `depth`; the top-level call passes 0.
///
/// Entries are sorted by key prefix, then each run of equal prefixes by the next 8 bytes of their
/// keys, and so on. Comparisons never read the arena, and each key is read again only once per 8
/// bytes it shares with other keys, such as the hashed address of storage keys. The key prefixes
/// are left as they were.
fn sort_entries(arena: &[u8], entries: &mut [Entry], depth: usize) {
    entries.par_sort_unstable_by_key(|entry| entry.key_prefix);

    let depth = depth + 8;
    let runs = entries
        .chunk_by_mut(|a, b| a.key_prefix == b.key_prefix)
        .filter(|run| run.len() > 1)
        .collect::<Vec<_>>();
    runs.into_par_iter().for_each(|run| {
        if run.iter().all(|entry| entry.key_len <= depth) {
            // The keys end within the compared bytes, so they are equal up to the zero padding of
            // their prefixes, and shorter keys sort first.
            run.sort_unstable_by_key(|entry| (entry.key_len, entry.offset));
        } else {
            let prefix = run[0].key_prefix;
            for entry in run.iter_mut() {
                entry.key_prefix = key_prefix(entry.key(arena).get(depth..).unwrap_or_default());
            }
            sort_entries(arena, run, depth);
            for entry in run.iter_mut() {
                entry.key_prefix = prefix;
            }
        }
    });
}

/// Returns the first 8 bytes of `key` as a big-endian integer, zero-padded if the key is shorter.
///
/// Prefixes order like the keys they come from: if the prefix of `a` is less than the prefix of
/// `b`, then `a < b`. Equal prefixes don't imply equal keys.
fn key_prefix(key: &[u8]) -> u64 {
    let mut prefix = [0; 8];
    let len = key.len().min(prefix.len());
    prefix[..len].copy_from_slice(&key[..len]);
    u64::from_be_bytes(prefix)
}

/// Hints the CPU to start loading the key and value of `entry` into its cache.
#[inline]
fn prefetch(arena: &[u8], entry: &Entry) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `_mm_prefetch` is only a hint that never faults, and the pointer is in `arena`.
    unsafe {
        _mm_prefetch::<_MM_HINT_T0>(arena[entry.offset..].as_ptr().cast());
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = (arena, entry);
}

/// The next entry of a sorted run in the merge heap of [`EtlIter`].
///
/// Ordered so that [`BinaryHeap`], a max-heap, yields the smallest key first, and of entries with
/// equal keys the one from the earliest run.
#[derive(Debug)]
struct HeapEntry {
    /// The first 8 bytes of the key, see [`key_prefix`].
    key_prefix: u64,
    /// The key and value.
    entry: (Vec<u8>, Vec<u8>),
    /// Index of the run the entry was read from.
    run: usize,
}

impl HeapEntry {
    fn new(entry: (Vec<u8>, Vec<u8>), run: usize) -> Self {
        Self { key_prefix: key_prefix(&entry.0), entry, run }
    }
}

impl Ord for HeapEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        other
            .key_prefix
            .cmp(&self.key_prefix)
            .then_with(|| other.entry.0.cmp(&self.entry.0))
            .then(other.run.cmp(&self.run))
    }
}

impl PartialOrd for HeapEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for HeapEntry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for HeapEntry {}

/// A run of entries sorted by key, merged by [`EtlIter`].
#[derive(Debug)]
enum SortedRun<'a> {
    /// A temporary ETL file.
    File {
        /// Buffered reader over the file.
        reader: BufReader<&'a mut NamedTempFile>,
        /// Number of entries left to read.
        remaining: usize,
    },
    /// The in-memory buffer of the [`Collector`].
    Memory {
        /// Keys and values of the entries.
        arena: &'a [u8],
        /// Entries left to read.
        entries: slice::Iter<'a, Entry>,
    },
}

impl SortedRun<'_> {
    /// Reads the next entry of the run.
    fn read_next(&mut self) -> io::Result<Option<(Vec<u8>, Vec<u8>)>> {
        let mut entry = Default::default();
        Ok(self.read_next_into(&mut entry)?.then_some(entry))
    }

    /// Reads the next entry of the run into `entry`, reusing its buffers, and returns whether
    /// there was one.
    fn read_next_into(&mut self, (key, value): &mut (Vec<u8>, Vec<u8>)) -> io::Result<bool> {
        match self {
            Self::File { reader, remaining } => {
                if *remaining == 0 {
                    return Ok(false)
                }

                key.resize(read_len(reader)?, 0);
                value.resize(read_len(reader)?, 0);

                reader.read_exact(key)?;
                reader.read_exact(value)?;

                *remaining -= 1;
            }
            Self::Memory { arena, entries } => {
                if let Some(ahead) = entries.as_slice().get(PREFETCH_DISTANCE) {
                    prefetch(arena, ahead);
                }
                let Some(entry) = entries.next() else { return Ok(false) };
                let (next_key, next_value) = entry.key_value(arena).split_at(entry.key_len);
                key.clear();
                key.extend_from_slice(next_key);
                value.clear();
                value.extend_from_slice(next_value);
            }
        }
        Ok(true)
    }
}

/// A temporary ETL file.
///
/// Holds the entries of a sorted run, each as the key length and the value length, encoded as
/// unsigned LEB128 varints, followed by the key and the value.
#[derive(Debug)]
struct EtlFile {
    file: NamedTempFile,
    len: usize,
}

impl EtlFile {
    /// Create a new file with the given entries (which should be pre-sorted) at the given path.
    ///
    /// The file will be a temporary file.
    fn new(dir: &Path, arena: &[u8], entries: &[Entry]) -> std::io::Result<Self> {
        let file = NamedTempFile::new_in(dir)?;
        let mut w = BufWriter::with_capacity(WRITE_BUFFER_CAPACITY, file);
        for (index, entry) in entries.iter().enumerate() {
            if let Some(ahead) = entries.get(index + PREFETCH_DISTANCE) {
                prefetch(arena, ahead);
            }
            write_len(&mut w, entry.key_len)?;
            write_len(&mut w, entry.value_len)?;
            w.write_all(entry.key_value(arena))?;
        }

        Ok(Self { file: w.into_inner()?, len: entries.len() })
    }
}

/// Writes `len` as an unsigned LEB128 varint, which takes one byte for lengths below 128.
fn write_len(writer: &mut impl Write, mut len: usize) -> io::Result<()> {
    let mut buf = [0; usize::BITS.div_ceil(7) as usize];
    let mut size = 0;
    while len >= 0x80 {
        buf[size] = len as u8 | 0x80;
        len >>= 7;
        size += 1;
    }
    buf[size] = len as u8;
    writer.write_all(&buf[..=size])
}

/// Reads a length written by [`write_len`].
fn read_len(reader: &mut impl Read) -> io::Result<usize> {
    let mut len = 0;
    for shift in (0..usize::BITS).step_by(7) {
        let mut byte = [0];
        reader.read_exact(&mut byte)?;
        len |= usize::from(byte[0] & 0x7f) << shift;
        if byte[0] < 0x80 {
            return Ok(len)
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "ETL entry length overflows usize"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{TxHash, TxNumber};
    use rand::Rng;

    /// Returns random entries whose keys are a random-length prefix of a fixed 48-byte key
    /// followed by 0 to 10 bytes out of `0`, `1` and `u8::MAX`, so that keys often share long
    /// prefixes, are prefixes of each other, end in zero bytes or are equal. Values are random
    /// bytes of 0 to 40 bytes.
    fn random_entries(len: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut rng = rand::rng();
        let shared_key = TxHash::random().iter().chain(&[0; 16]).copied().collect::<Vec<_>>();
        (0..len)
            .map(|_| {
                let mut key = shared_key[..rng.random_range(0..=shared_key.len())].to_vec();
                for _ in 0..rng.random_range(0..=10) {
                    key.push([0, 1, u8::MAX][rng.random_range(0..3)]);
                }
                let value = (0..rng.random_range(0..=40)).map(|_| rng.random()).collect();
                (key, value)
            })
            .collect()
    }

    /// Returns the entries a collector returns for `entries`: sorted by key, entries with equal
    /// keys in insertion order, and with compressed values.
    fn sorted(entries: Vec<(Vec<u8>, Vec<u8>)>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut entries =
            entries.into_iter().map(|(key, value)| (key, value.compress())).collect::<Vec<_>>();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        entries
    }

    /// Inserts `entries` into a collector with the given buffer capacity, and asserts that it
    /// returns them sorted by key, and entries with equal keys in insertion order.
    fn assert_sorted(entries: Vec<(Vec<u8>, Vec<u8>)>, buffer_capacity_bytes: usize) {
        let mut collector = Collector::<Vec<u8>, Vec<u8>>::new(buffer_capacity_bytes, None);
        for (key, value) in entries.clone() {
            collector.insert(key, value).unwrap();
        }
        assert_eq!(collector.len(), entries.len());

        let expected = sorted(entries);

        // Iterating twice returns the same entries.
        for _ in 0..2 {
            let mut iter = collector.iter().unwrap();
            let mut entries = Vec::new();
            while let Some(peeked) = iter.peek().cloned() {
                let entry = iter.next().unwrap().unwrap();
                assert_eq!(entry, peeked);
                entries.push(entry);
            }
            assert!(iter.next().is_none());
            assert_eq!(entries, expected);
        }

        // `for_each_sorted` returns the same entries, also when called again or after `iter`.
        for _ in 0..2 {
            assert_eq!(for_each_sorted(&mut collector), expected);
        }
    }

    /// Returns the entries of `collector` in the order `for_each_sorted` passes them.
    fn for_each_sorted(collector: &mut Collector<Vec<u8>, Vec<u8>>) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut entries = Vec::new();
        collector
            .for_each_sorted(|key, value| {
                entries.push((key.to_vec(), value.to_vec()));
                io::Result::Ok(())
            })
            .unwrap();
        entries
    }

    #[test]
    fn etl_hashes() {
        let mut entries: Vec<_> =
            (0..10_000).map(|id| (TxHash::random(), id as TxNumber)).collect();

        let mut collector = Collector::new(1024, None);
        assert!(collector.dir.is_none());

        for (k, v) in entries.clone() {
            collector.insert(k, v).unwrap();
        }
        entries.sort_unstable_by_key(|entry| entry.0);

        for (id, entry) in collector.iter().unwrap().enumerate() {
            let expected = entries[id];
            assert_eq!(entry.unwrap(), (expected.0.encode().to_vec(), expected.1.compress()));
        }

        let temp_dir_path = collector.dir.as_ref().unwrap().path().to_path_buf();

        collector.clear();
        assert!(collector.dir.is_none());
        assert!(collector.files.is_empty());
        assert!(collector.arena.is_empty());
        assert!(collector.entries.is_empty());
        assert_eq!(collector.len, 0);
        assert!(collector.is_empty());
        assert!(!temp_dir_path.exists());
    }

    #[test]
    fn etl_random_entries() {
        // Without spilling, spilling a few files with the in-memory buffer left over, and
        // spilling hundreds of small files.
        for buffer_capacity_bytes in [usize::MAX, 16 * 1024, 64] {
            assert_sorted(random_entries(5_000), buffer_capacity_bytes);
        }
    }

    #[test]
    fn etl_duplicate_keys() {
        let keys: [&[u8]; 5] = [&[], &[0], &[0, 0], &[1; 40], &[1; 41]];
        let entries = (0..1_000u32)
            .map(|index| (keys[index as usize % keys.len()].to_vec(), index.to_be_bytes().to_vec()))
            .collect::<Vec<_>>();
        for buffer_capacity_bytes in [usize::MAX, 1024] {
            assert_sorted(entries.clone(), buffer_capacity_bytes);
        }
    }

    #[test]
    fn etl_empty() {
        let mut collector = Collector::<Vec<u8>, Vec<u8>>::new(1024, None);
        assert!(collector.is_empty());

        let mut iter = collector.iter().unwrap();
        assert!(iter.peek().is_none());
        assert!(iter.next().is_none());
        assert!(for_each_sorted(&mut collector).is_empty());
        assert!(collector.dir.is_none());
    }

    #[test]
    fn etl_insert_encoded() {
        let entries: Vec<_> = (0..2_000).map(|id| (TxHash::random(), id as TxNumber)).collect();
        // Without spilling, and merging files with the in-memory buffer.
        for buffer_capacity_bytes in [usize::MAX, 1024] {
            let mut encoded = Collector::<TxHash, TxNumber>::new(buffer_capacity_bytes, None);
            let mut typed = Collector::<TxHash, TxNumber>::new(buffer_capacity_bytes, None);
            for (key, value) in entries.iter().copied() {
                encoded.insert_encoded(key.as_slice(), value).unwrap();
                typed.insert(key, value).unwrap();
            }
            assert_eq!(encoded.len(), entries.len());
            assert_eq!(
                encoded.iter().unwrap().collect::<io::Result<Vec<_>>>().unwrap(),
                typed.iter().unwrap().collect::<io::Result<Vec<_>>>().unwrap()
            );
        }
    }

    #[test]
    fn etl_for_each_sorted_stops_at_error() {
        let entries = random_entries(1_000);
        let expected = sorted(entries.clone());
        // Without spilling, and merging files with the in-memory buffer.
        for buffer_capacity_bytes in [usize::MAX, 1024] {
            let mut collector = Collector::<Vec<u8>, Vec<u8>>::new(buffer_capacity_bytes, None);
            for (key, value) in entries.clone() {
                collector.insert(key, value).unwrap();
            }

            let mut visited = Vec::new();
            let err = collector
                .for_each_sorted(|key, value| {
                    if visited.len() == 500 {
                        return Err(io::Error::other("stop"))
                    }
                    visited.push((key.to_vec(), value.to_vec()));
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(err.to_string(), "stop");
            assert_eq!(visited, expected[..500]);

            // The collector is left intact.
            assert_eq!(for_each_sorted(&mut collector), expected);
        }
    }

    #[test]
    fn etl_len_encoding() {
        for len in [0, 1, 0x7f, 0x80, 300, u32::MAX as usize, usize::MAX] {
            let mut buf = Vec::new();
            write_len(&mut buf, len).unwrap();
            assert_eq!(buf.len(), (usize::BITS - len.leading_zeros()).div_ceil(7).max(1) as usize);
            assert_eq!(read_len(&mut buf.as_slice()).unwrap(), len);
        }

        let err = read_len(&mut [0x80; 10].as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(err.to_string(), "ETL entry length overflows usize");
    }

    #[test]
    fn etl_insert_after_clear() {
        let mut collector = Collector::<Vec<u8>, Vec<u8>>::new(64, None);
        for (key, value) in random_entries(100) {
            collector.insert(key, value).unwrap();
        }
        collector.clear();

        let entries = random_entries(100);
        for (key, value) in entries.clone() {
            collector.insert(key, value).unwrap();
        }
        assert_eq!(
            collector.iter().unwrap().collect::<io::Result<Vec<_>>>().unwrap(),
            sorted(entries)
        );
    }
}
