//! High-density, set-associative concurrent caches for execution state.
//!
//! Replaces direct-mapped 128-byte-per-entry buckets with packed set-associative buckets:
//! - [`StorageCache`]: 8-way set-associative, 704 bytes/bucket (88 bytes/entry vs 128 baseline),
//!   64-byte header holding combined seqlock+epoch+hand, 8x16-bit SIMD-matched tags, and all 8 high
//!   32-bit address words (`a2`) for a 48-bit cache-line-0 filter, followed by 8 contiguous 80-byte
//!   slots (each spanning at most 2 cache lines). Pure read-only seqlock hits (zero atomic writes
//!   on `get()`), O(1) epoch-based `clear()`.
//! - [`AccountCache`]: 10-slot variable-width (1-slot 48B for EOAs with u128 balance / absent
//!   accounts, 2-slot 96B for contracts / large balances), 512 bytes/bucket, 8-bit SIMD-matched
//!   tags, combined seqlock+epoch, pure read-only hits, O(1) epoch-based `clear()`.
//! - [`CodeCache`]: 8-way set-associative, 384 bytes/bucket (48 bytes/entry vs 128 baseline),
//!   16-bit SIMD-matched tags with lock-free miss check, bucket spinlock for `Arc` cloning.

use alloy_primitives::{Address, StorageKey, StorageValue, B256, U256};
use core::{cell::UnsafeCell, mem::MaybeUninit};
use reth_concurrency::sync::atomic::{fence, AtomicU16, AtomicU32, AtomicU64, AtomicU8, Ordering};
use reth_primitives_traits::{Account, Bytecode};

/// Per-cache random hash keys.
///
/// Addresses and storage slots are attacker-chosen, so fixed public mixing constants would let
/// anyone craft keys that all land in one bucket. Each cache derives its own keys from std's
/// randomly seeded `std::collections::hash_map::RandomState` at construction.
#[derive(Clone, Copy, Debug)]
pub(crate) struct HashKeys([u64; 6]);

impl HashKeys {
    pub(crate) fn random() -> Self {
        use core::hash::{BuildHasher, Hasher};
        let state = std::collections::hash_map::RandomState::new();
        let mut keys = [0u64; 6];
        for (i, key) in keys.iter_mut().enumerate() {
            let mut h = state.build_hasher();
            h.write_u64(i as u64);
            // Odd keys keep the folded multiplies full-rank.
            *key = h.finish() | 1;
        }
        Self(keys)
    }
}

/// Bit layout of `seq_epoch`: bit 0 = lock, bits 1..33 = 32-bit write seq, bits 33..64 = 31-bit
/// epoch.
const EPOCH_SHIFT: u32 = 33;
const EPOCH_STEP: u64 = 1u64 << EPOCH_SHIFT;
const EPOCH_MASK: u64 = !((1u64 << EPOCH_SHIFT) - 1);
const SEQ_MASK: u64 = ((1u64 << EPOCH_SHIFT) - 1) & !1u64;

/// Outcome of inserting an entry into a cache bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InsertDelta {
    /// Net change to the number of live entries (`+1`, `0`, or `-1` for variable-width buckets).
    pub(crate) size_delta: isize,
    /// Number of distinct keys evicted to make room.
    pub(crate) collisions: u64,
}

impl InsertDelta {
    pub(crate) const UPDATED: Self = Self { size_delta: 0, collisions: 0 };
    pub(crate) const INSERTED_NEW: Self = Self { size_delta: 1, collisions: 0 };
    pub(crate) const EVICTED_ONE: Self = Self { size_delta: 0, collisions: 1 };
}

#[inline(always)]
const fn folded_mul(a: u64, b: u64) -> u64 {
    let prod = (a as u128).wrapping_mul(b as u128);
    (prod as u64) ^ ((prod >> 64) as u64)
}

#[inline(always)]
const fn fast_range(hash: u64, len: usize) -> usize {
    (((hash as u128).wrapping_mul(len as u128)) >> 64) as usize
}

#[inline(always)]
fn read_u64_ne(bytes: &[u8], offset: usize) -> u64 {
    u64::from_ne_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

#[inline(always)]
fn read_u32_ne(bytes: &[u8], offset: usize) -> u32 {
    u32::from_ne_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

#[inline(always)]
pub(crate) fn extract_addr_words(addr: &Address) -> (u64, u64, u32) {
    let b = addr.as_slice();
    (read_u64_ne(b, 0), read_u64_ne(b, 8), read_u32_ne(b, 16))
}

#[inline(always)]
fn extract_b256_words(key: &B256) -> (u64, u64, u64, u64) {
    let s = key.as_slice();
    (read_u64_ne(s, 0), read_u64_ne(s, 8), read_u64_ne(s, 16), read_u64_ne(s, 24))
}

#[inline(always)]
const fn hash_addr_words(k: &HashKeys, a0: u64, a1: u64, a2: u32) -> u64 {
    let k = &k.0;
    folded_mul(folded_mul(a0 ^ k[0], a1 ^ k[1]) ^ (a2 as u64), k[2])
}

#[inline(always)]
#[expect(clippy::too_many_arguments)]
const fn hash_storage_words(
    k: &HashKeys,
    a0: u64,
    a1: u64,
    a2: u32,
    s0: u64,
    s1: u64,
    s2: u64,
    s3: u64,
) -> u64 {
    let k = &k.0;
    let h0 = folded_mul(a0 ^ k[0], s0 ^ k[1]);
    let h1 = folded_mul(a1 ^ k[2], s1 ^ k[3]);
    let h2 = folded_mul((a2 as u64) ^ k[4], s2 ^ k[5]);
    folded_mul((h0 ^ h1) ^ s3, h2 ^ k[0])
}

#[inline(always)]
const fn hash_b256_words(k: &HashKeys, s0: u64, s1: u64, s2: u64, s3: u64) -> u64 {
    let k = &k.0;
    let h0 = folded_mul(s0 ^ k[0], s1 ^ k[1]);
    let h1 = folded_mul(s2 ^ k[2], s3 ^ k[3]);
    folded_mul(h0 ^ k[4], h1 ^ k[5])
}

/// A bucket type with an empty, unlocked state at epoch zero.
///
/// # Safety
///
/// With native atomics, the all-zero bit pattern must be that empty state.
unsafe trait EmptyBucket: Sized {
    /// Returns an empty bucket. Only deterministic simulation needs to construct one; native
    /// builds allocate zeroed memory instead.
    #[cfg(all(feature = "fuzz", dst))]
    fn empty() -> Self;
}

/// Allocates `len` empty buckets (at most `DST_MAX_BUCKETS` under deterministic simulation).
///
/// Natively this is one zeroed allocation: all-zero bytes are an empty bucket (atomics read zero,
/// `MaybeUninit` slots need no initialization), and the kernel maps the pages lazily, so a large
/// cache costs nothing until it is written. Under deterministic simulation the atomics are
/// scheduler-tracked objects that are not valid when zeroed, so each bucket is constructed.
fn new_buckets<T: EmptyBucket>(len: usize) -> Box<[T]> {
    assert!(len > 0 && size_of::<T>() > 0);
    #[cfg(all(feature = "fuzz", dst))]
    {
        // Simulated atomics are heap objects tracked by the scheduler, so a full-size cache (4 GiB
        // by default) would take minutes to build. Simulation exercises the cache's behaviour, not
        // its capacity, so cap it.
        const DST_MAX_BUCKETS: usize = 1 << 10;
        (0..len.min(DST_MAX_BUCKETS)).map(|_| T::empty()).collect()
    }
    #[cfg(not(all(feature = "fuzz", dst)))]
    {
        let layout = std::alloc::Layout::array::<T>(len).expect("valid allocation layout");
        // SAFETY: `layout.size() > 0` by the assertion above.
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        let slice_ptr = core::ptr::slice_from_raw_parts_mut(ptr.cast::<T>(), len);
        // SAFETY: `ptr` was allocated with the global allocator using `Layout::array::<T>(len)`,
        // and `EmptyBucket` guarantees all-zero bytes are a valid empty `T`.
        unsafe { Box::from_raw(slice_ptr) }
    }
}

/// Backs off inside a spin-wait loop. Under deterministic simulation this yields to the scheduler,
/// which would otherwise never run the thread holding the lock.
#[inline(always)]
fn spin_wait() {
    #[cfg(all(feature = "fuzz", dst))]
    reth_concurrency::sync::thread::yield_now();
    #[cfg(not(all(feature = "fuzz", dst)))]
    core::hint::spin_loop();
}

/// Hints the CPU to pull the cache line holding `ptr` into L1. Never faults, on any address.
#[inline(always)]
fn prefetch_line(ptr: *const u8) {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `_mm_prefetch` is a pure hint: it never faults or dereferences in the abstract
    // machine, whatever the address.
    unsafe {
        core::arch::x86_64::_mm_prefetch(ptr.cast::<i8>(), core::arch::x86_64::_MM_HINT_T0);
    }
    #[cfg(not(target_arch = "x86_64"))]
    let _ = ptr;
}

/// A cache whose inserts can be split into locate (hash and prefetch the bucket) and insert, so
/// that a batch of writes overlaps the memory latency of its random bucket accesses.
pub(crate) trait PipelinedInsert<'a> {
    /// A located insert: bucket index, tag and the entry to write.
    type Prep: Default;
    /// Performs the insert of a prepared entry.
    fn insert_prepared(&self, prep: &Self::Prep) -> InsertDelta;
}

const PIPE_DEPTH: usize = 16;

/// Software-pipelined batch insert: each entry's bucket is prefetched when it is prepared and the
/// entry is inserted [`PIPE_DEPTH`] pushes later.
/// Inserts happen in push order, so the final cache contents equal inserting one by one.
pub(crate) struct InsertPipeline<'a, C: PipelinedInsert<'a>> {
    cache: &'a C,
    ring: [C::Prep; PIPE_DEPTH],
    pushed: usize,
    done: usize,
    /// Accumulated net change in live entries.
    pub(crate) size_delta: isize,
    /// Accumulated evictions.
    pub(crate) collisions: u64,
}

impl<'a, C: PipelinedInsert<'a>> InsertPipeline<'a, C> {
    pub(crate) fn new(cache: &'a C) -> Self {
        Self {
            cache,
            ring: core::array::from_fn(|_| C::Prep::default()),
            pushed: 0,
            done: 0,
            size_delta: 0,
            collisions: 0,
        }
    }

    #[inline(always)]
    fn insert_oldest(&mut self) {
        let delta = self.cache.insert_prepared(&self.ring[self.done % PIPE_DEPTH]);
        self.done += 1;
        self.size_delta += delta.size_delta;
        self.collisions += delta.collisions;
    }

    /// Queues a prepared insert (whose bucket header was already prefetched).
    #[inline]
    pub(crate) fn push(&mut self, prep: C::Prep) {
        if self.pushed - self.done == PIPE_DEPTH {
            self.insert_oldest();
        }
        self.ring[self.pushed % PIPE_DEPTH] = prep;
        self.pushed += 1;
    }

    /// Performs every queued insert.
    #[inline]
    pub(crate) fn flush(&mut self) {
        while self.done < self.pushed {
            self.insert_oldest();
        }
    }
}

/// Matches an 8-lane array of `u16` tags stored in `(t0, t1)` against `target`.
/// Returns a bitmask with bit `2 * way` set for each matching lane `way in 0..8`.
#[inline(always)]
fn match_tags_u16_8_raw(t0: u64, t1: u64, target: u16) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is baseline on all x86_64 targets.
        unsafe {
            use core::arch::x86_64::*;
            let v = _mm_set_epi64x(t1 as i64, t0 as i64);
            let needle = _mm_set1_epi16(target as i16);
            let cmp = _mm_cmpeq_epi16(v, needle);
            (_mm_movemask_epi8(cmp) as u32) & 0x5555
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut mask = 0u32;
        for i in 0..4 {
            if ((t0 >> (i * 16)) as u16) == target {
                mask |= 1u32 << (i * 2);
            }
        }
        for i in 0..4 {
            if ((t1 >> (i * 16)) as u16) == target {
                mask |= 1u32 << ((i + 4) * 2);
            }
        }
        mask
    }
}

#[inline(always)]
fn match_tags_u16_8(tags: &[AtomicU64; 2], target: u16) -> u32 {
    match_tags_u16_8_raw(tags[0].load(Ordering::Relaxed), tags[1].load(Ordering::Relaxed), target)
}

#[inline(always)]
fn set_tag_u16_8(tags: &[AtomicU64; 2], way: usize, tag: u16) {
    let word_idx = way >> 2;
    let shift = (way & 3) * 16;
    let cur = tags[word_idx].load(Ordering::Relaxed);
    let next = (cur & !(0xFFFFu64 << shift)) | ((tag as u64) << shift);
    tags[word_idx].store(next, Ordering::Relaxed);
}

/// Matches a 10-lane array of `u8` tags stored in `(t0, t1)` against `target`.
/// Returns a bitmask with bit `way` set for each matching lane `way in 0..10`.
#[inline(always)]
fn match_tags_u8_10_raw(t0: u64, t1: u64, target: u8) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        // SAFETY: SSE2 is baseline on all x86_64 targets.
        unsafe {
            use core::arch::x86_64::*;
            let v = _mm_set_epi64x(t1 as i64, t0 as i64);
            let needle = _mm_set1_epi8(target as i8);
            let cmp = _mm_cmpeq_epi8(v, needle);
            (_mm_movemask_epi8(cmp) as u32) & 0x03FF
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let mut mask = 0u32;
        for i in 0..8 {
            if ((t0 >> (i * 8)) as u8) == target {
                mask |= 1u32 << i;
            }
        }
        for i in 0..2 {
            if ((t1 >> (i * 8)) as u8) == target {
                mask |= 1u32 << (i + 8);
            }
        }
        mask
    }
}

#[inline(always)]
fn match_tags_u8_10(tags_lo: &AtomicU64, tags_hi: &AtomicU16, target: u8) -> u32 {
    match_tags_u8_10_raw(
        tags_lo.load(Ordering::Relaxed),
        tags_hi.load(Ordering::Relaxed) as u64,
        target,
    )
}

#[inline(always)]
fn get_tag_u8_10(tags_lo: &AtomicU64, tags_hi: &AtomicU16, way: usize) -> u8 {
    if way < 8 {
        (tags_lo.load(Ordering::Relaxed) >> (way * 8)) as u8
    } else {
        (tags_hi.load(Ordering::Relaxed) >> ((way - 8) * 8)) as u8
    }
}

#[inline(always)]
fn set_tag_u8_10(tags_lo: &AtomicU64, tags_hi: &AtomicU16, way: usize, tag: u8) {
    if way < 8 {
        let shift = way * 8;
        let cur = tags_lo.load(Ordering::Relaxed);
        let next = (cur & !(0xFFu64 << shift)) | ((tag as u64) << shift);
        tags_lo.store(next, Ordering::Relaxed);
    } else {
        let shift = (way - 8) * 8;
        let cur = tags_hi.load(Ordering::Relaxed);
        let next = (cur & !(0xFFu16 << shift)) | ((tag as u16) << shift);
        tags_hi.store(next, Ordering::Relaxed);
    }
}

/// Acquires the odd-bit seqlock on `seq_epoch`, returning the even value before locking.
#[inline(always)]
fn lock_seq_epoch(seq_epoch: &AtomicU64) -> u64 {
    let mut s = seq_epoch.load(Ordering::Relaxed);
    loop {
        if (s & 1) != 0 {
            spin_wait();
            s = seq_epoch.load(Ordering::Relaxed);
            continue;
        }
        match seq_epoch.compare_exchange_weak(s, s | 1, Ordering::Acquire, Ordering::Relaxed) {
            Ok(_) => {
                // Order the odd (locked) sequence before every data store that follows, so a
                // reader that observes any new data also observes the odd sequence on re-check
                // (as crossbeam's `SeqLock::write` does).
                fence(Ordering::Release);
                return s;
            }
            Err(actual) => s = actual,
        }
    }
}

/// Computes the unlocked next `seq_epoch` value for `cur_epoch` (already shifted by `EPOCH_SHIFT`).
#[inline(always)]
const fn next_seq_epoch(prev_even: u64, cur_epoch: u64) -> u64 {
    let next_seq = prev_even.wrapping_add(2) & SEQ_MASK;
    cur_epoch | next_seq
}

// ============================================================================
// StorageCache: 8-way set-associative, 704 bytes/bucket (88 bytes/entry)
// ============================================================================

/// Size in bytes of one 8-way [`StorageCache`] bucket (11 cache lines).
pub(crate) const STORAGE_BUCKET_BYTES: usize = 704;
/// Number of entries per [`StorageCache`] bucket.
pub(crate) const STORAGE_WAYS: usize = 8;

#[repr(C, align(64))]
struct StorageBucket {
    /// Combined lock bit (0), 32-bit seq (1..33), and 31-bit epoch (33..64).
    seq_epoch: AtomicU64,
    /// Next victim slot for round-robin FIFO eviction (writer-only under lock).
    evict_hand: AtomicU8,
    _pad: [u8; 7],
    /// 8 x 16-bit tags (`0` = empty, `1..=65535` = active).
    tags: [AtomicU64; 2],
    /// High 4 bytes of Address (`addr[16..20]`) for all 8 ways, resident in cache line 0.
    a2: [AtomicU32; STORAGE_WAYS],
    /// 8 contiguous 80-byte slots: `[a0, a1, s0, s1, s2, s3, v0, v1, v2, v3]`.
    slots: [[AtomicU64; 10]; STORAGE_WAYS],
}

#[cfg(not(all(feature = "fuzz", dst)))]
const _: () = assert!(size_of::<StorageBucket>() == STORAGE_BUCKET_BYTES);

// SAFETY: it holds only atomics and padding, all zero when empty.
unsafe impl EmptyBucket for StorageBucket {
    #[cfg(all(feature = "fuzz", dst))]
    fn empty() -> Self {
        Self {
            seq_epoch: AtomicU64::new(0),
            evict_hand: AtomicU8::new(0),
            _pad: [0; 7],
            tags: core::array::from_fn(|_| AtomicU64::new(0)),
            a2: core::array::from_fn(|_| AtomicU32::new(0)),
            slots: core::array::from_fn(|_| core::array::from_fn(|_| AtomicU64::new(0))),
        }
    }
}

impl StorageBucket {
    #[inline(always)]
    #[expect(clippy::too_many_arguments)]
    fn write_entry(
        &self,
        way: usize,
        tag: u16,
        a0: u64,
        a1: u64,
        a2: u32,
        s0: u64,
        s1: u64,
        s2: u64,
        s3: u64,
        val: StorageValue,
    ) {
        let w = &self.slots[way];
        let limbs = val.as_limbs();
        w[0].store(a0, Ordering::Relaxed);
        w[1].store(a1, Ordering::Relaxed);
        w[2].store(s0, Ordering::Relaxed);
        w[3].store(s1, Ordering::Relaxed);
        w[4].store(s2, Ordering::Relaxed);
        w[5].store(s3, Ordering::Relaxed);
        w[6].store(limbs[0], Ordering::Relaxed);
        w[7].store(limbs[1], Ordering::Relaxed);
        w[8].store(limbs[2], Ordering::Relaxed);
        w[9].store(limbs[3], Ordering::Relaxed);
        self.a2[way].store(a2, Ordering::Relaxed);
        set_tag_u16_8(&self.tags, way, tag);
    }

    #[inline(always)]
    fn write_value_only(&self, way: usize, val: StorageValue) {
        let w = &self.slots[way];
        let limbs = val.as_limbs();
        w[6].store(limbs[0], Ordering::Relaxed);
        w[7].store(limbs[1], Ordering::Relaxed);
        w[8].store(limbs[2], Ordering::Relaxed);
        w[9].store(limbs[3], Ordering::Relaxed);
    }
}

/// A storage write located in its bucket ahead of the insert (see [`InsertPipeline`]).
///
/// The slot and value stay borrowed from the post-state, keeping the queued entry small.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StoragePrep<'a> {
    idx: usize,
    tag: u16,
    a2: u32,
    a0: u64,
    a1: u64,
    slot: &'a U256,
    val: &'a StorageValue,
}

impl Default for StoragePrep<'_> {
    fn default() -> Self {
        Self { idx: 0, tag: 0, a2: 0, a0: 0, a1: 0, slot: &U256::ZERO, val: &U256::ZERO }
    }
}

/// Big-endian 64-bit words of a storage slot, as [`StorageKey`] bytes would load them.
#[inline(always)]
const fn slot_words(slot_u256: &U256) -> [u64; 4] {
    let limbs = slot_u256.as_limbs();
    if cfg!(target_endian = "little") {
        [limbs[3].swap_bytes(), limbs[2].swap_bytes(), limbs[1].swap_bytes(), limbs[0].swap_bytes()]
    } else {
        [limbs[3], limbs[2], limbs[1], limbs[0]]
    }
}

/// Concurrent 8-way set-associative storage cache.
pub(crate) struct StorageCache {
    buckets: Box<[StorageBucket]>,
    keys: HashKeys,
    /// Current epoch pre-shifted by `EPOCH_SHIFT` (starts at `1 << 33`, wraps at `0`).
    epoch: AtomicU64,
}

impl core::fmt::Debug for StorageCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("StorageCache").field("capacity", &self.capacity()).finish_non_exhaustive()
    }
}

impl StorageCache {
    pub(crate) fn new_for_bytes(storage_bytes: usize) -> Self {
        let num_buckets = (storage_bytes / STORAGE_BUCKET_BYTES).max(1);
        let buckets = new_buckets::<StorageBucket>(num_buckets);
        Self { buckets, keys: HashKeys::random(), epoch: AtomicU64::new(EPOCH_STEP) }
    }

    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.buckets.len() * STORAGE_WAYS
    }

    #[inline]
    pub(crate) fn clear(&self) {
        let prev = self.epoch.fetch_add(EPOCH_STEP, Ordering::AcqRel);
        if prev.wrapping_add(EPOCH_STEP) == 0 {
            self.epoch.store(EPOCH_STEP, Ordering::Release);
            for b in &self.buckets {
                let s = lock_seq_epoch(&b.seq_epoch);
                b.seq_epoch.store(next_seq_epoch(s, 0), Ordering::Release);
            }
        }
    }

    #[inline]
    pub(crate) fn get(&self, addr: &Address, slot: &StorageKey) -> Option<StorageValue> {
        let (a0, a1, a2) = extract_addr_words(addr);
        let (s0, s1, s2, s3) = extract_b256_words(slot);
        let h = hash_storage_words(&self.keys, a0, a1, a2, s0, s1, s2, s3);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };
        self.get_in_bucket(idx, tag, a0, a1, a2, s0, s1, s2, s3)
    }

    #[inline]
    pub(crate) fn insert(
        &self,
        addr: &Address,
        slot: &StorageKey,
        val: StorageValue,
    ) -> (usize, InsertDelta) {
        let (a0, a1, a2) = extract_addr_words(addr);
        let (s0, s1, s2, s3) = extract_b256_words(slot);
        self.insert_words(a0, a1, a2, s0, s1, s2, s3, val)
    }

    /// Hashes a storage write and prefetches its bucket header, without touching the bucket.
    #[inline]
    pub(crate) fn prepare_with_addr_words<'a>(
        &self,
        a0: u64,
        a1: u64,
        a2: u32,
        slot_u256: &'a U256,
        val: &'a StorageValue,
    ) -> StoragePrep<'a> {
        let s = slot_words(slot_u256);
        let h = hash_storage_words(&self.keys, a0, a1, a2, s[0], s[1], s[2], s[3]);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };
        // SAFETY: `idx < self.buckets.len()` (fast_range).
        let base = unsafe { self.buckets.as_ptr().add(idx) }.cast::<u8>();
        for line in 0..STORAGE_BUCKET_BYTES / 64 {
            prefetch_line(base.wrapping_add(line * 64));
        }
        StoragePrep { idx, tag, a2, a0, a1, slot: slot_u256, val }
    }

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn insert_words(
        &self,
        a0: u64,
        a1: u64,
        a2: u32,
        s0: u64,
        s1: u64,
        s2: u64,
        s3: u64,
        val: StorageValue,
    ) -> (usize, InsertDelta) {
        let h = hash_storage_words(&self.keys, a0, a1, a2, s0, s1, s2, s3);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };
        let delta = self.insert_in_bucket(idx, tag, a0, a1, a2, s0, s1, s2, s3, val);
        (idx, delta)
    }

    #[inline]
    pub(crate) fn get_or_try_insert_with<E>(
        &self,
        addr: &Address,
        slot: &StorageKey,
        f: impl FnOnce() -> Result<StorageValue, E>,
    ) -> Result<(bool, usize, Option<InsertDelta>, StorageValue), E> {
        let (a0, a1, a2) = extract_addr_words(addr);
        let (s0, s1, s2, s3) = extract_b256_words(slot);
        let h = hash_storage_words(&self.keys, a0, a1, a2, s0, s1, s2, s3);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };

        if let Some(v) = self.get_in_bucket(idx, tag, a0, a1, a2, s0, s1, s2, s3) {
            return Ok((true, idx, None, v));
        }

        let val = f()?;
        let delta = self.insert_in_bucket(idx, tag, a0, a1, a2, s0, s1, s2, s3, val);
        Ok((false, idx, Some(delta), val))
    }

    #[inline(always)]
    #[expect(clippy::too_many_arguments)]
    fn get_in_bucket(
        &self,
        idx: usize,
        tag: u16,
        a0: u64,
        a1: u64,
        a2: u32,
        s0: u64,
        s1: u64,
        s2: u64,
        s3: u64,
    ) -> Option<StorageValue> {
        // SAFETY: `idx = fast_range(h, self.buckets.len()) < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        let cur_epoch = self.epoch.load(Ordering::Acquire);

        'retry: loop {
            let se1 = bucket.seq_epoch.load(Ordering::Acquire);
            // Single check for both lock bit (bit 0) and matching 31-bit epoch.
            if ((se1 ^ cur_epoch) & (EPOCH_MASK | 1)) != 0 {
                if (se1 & 1) != 0 {
                    spin_wait();
                    continue;
                }
                return None;
            }

            let mut mask = match_tags_u16_8(&bucket.tags, tag);
            if mask == 0 {
                return None;
            }

            while mask != 0 {
                let way = (mask.trailing_zeros() >> 1) as usize;
                mask &= mask - 1;
                // 48-bit filter (16-bit tag + 32-bit a2) completes inside cache line 0.
                if bucket.a2[way].load(Ordering::Relaxed) != a2 {
                    continue;
                }
                let w = &bucket.slots[way];
                if w[0].load(Ordering::Relaxed) == a0 &&
                    w[1].load(Ordering::Relaxed) == a1 &&
                    w[2].load(Ordering::Relaxed) == s0 &&
                    w[3].load(Ordering::Relaxed) == s1 &&
                    w[4].load(Ordering::Relaxed) == s2 &&
                    w[5].load(Ordering::Relaxed) == s3
                {
                    let v0 = w[6].load(Ordering::Relaxed);
                    let v1 = w[7].load(Ordering::Relaxed);
                    let v2 = w[8].load(Ordering::Relaxed);
                    let v3 = w[9].load(Ordering::Relaxed);
                    fence(Ordering::Acquire);
                    if bucket.seq_epoch.load(Ordering::Relaxed) == se1 {
                        return Some(StorageValue::from_limbs([v0, v1, v2, v3]));
                    }
                    continue 'retry;
                }
            }

            return None;
        }
    }

    #[inline]
    #[expect(clippy::too_many_arguments)]
    fn insert_in_bucket(
        &self,
        idx: usize,
        tag: u16,
        a0: u64,
        a1: u64,
        a2: u32,
        s0: u64,
        s1: u64,
        s2: u64,
        s3: u64,
        val: StorageValue,
    ) -> InsertDelta {
        // SAFETY: `idx = fast_range(h, self.buckets.len()) < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        let se = lock_seq_epoch(&bucket.seq_epoch);
        let cur_epoch = self.epoch.load(Ordering::Acquire);

        if (se & EPOCH_MASK) != cur_epoch {
            bucket.tags[0].store(0, Ordering::Relaxed);
            bucket.tags[1].store(0, Ordering::Relaxed);
            bucket.evict_hand.store(1, Ordering::Relaxed);
            bucket.write_entry(0, tag, a0, a1, a2, s0, s1, s2, s3, val);
            bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
            return InsertDelta::INSERTED_NEW;
        }

        let t0 = bucket.tags[0].load(Ordering::Relaxed);
        let t1 = bucket.tags[1].load(Ordering::Relaxed);

        // Check for an existing matching key to update in place.
        let mut mask = match_tags_u16_8_raw(t0, t1, tag);
        while mask != 0 {
            let way = (mask.trailing_zeros() >> 1) as usize;
            mask &= mask - 1;
            if bucket.a2[way].load(Ordering::Relaxed) != a2 {
                continue;
            }
            let w = &bucket.slots[way];
            if w[0].load(Ordering::Relaxed) == a0 &&
                w[1].load(Ordering::Relaxed) == a1 &&
                w[2].load(Ordering::Relaxed) == s0 &&
                w[3].load(Ordering::Relaxed) == s1 &&
                w[4].load(Ordering::Relaxed) == s2 &&
                w[5].load(Ordering::Relaxed) == s3
            {
                bucket.write_value_only(way, val);
                bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
                return InsertDelta::UPDATED;
            }
        }

        // Look for an empty way using already-loaded tag words.
        let empty_mask = match_tags_u16_8_raw(t0, t1, 0);
        if empty_mask != 0 {
            let way = (empty_mask.trailing_zeros() >> 1) as usize;
            bucket.write_entry(way, tag, a0, a1, a2, s0, s1, s2, s3, val);
            bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
            return InsertDelta::INSERTED_NEW;
        }

        // Bucket full: round-robin FIFO eviction.
        let victim = (bucket.evict_hand.load(Ordering::Relaxed) as usize) & 7;
        bucket.evict_hand.store(((victim + 1) & 7) as u8, Ordering::Relaxed);
        bucket.write_entry(victim, tag, a0, a1, a2, s0, s1, s2, s3, val);
        bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
        InsertDelta::EVICTED_ONE
    }
}

impl<'a> PipelinedInsert<'a> for StorageCache {
    type Prep = StoragePrep<'a>;

    #[inline]
    fn insert_prepared(&self, p: &StoragePrep<'a>) -> InsertDelta {
        assert!(p.idx < self.buckets.len());
        let s = slot_words(p.slot);
        self.insert_in_bucket(p.idx, p.tag, p.a0, p.a1, p.a2, s[0], s[1], s[2], s[3], *p.val)
    }
}

// ============================================================================
// AccountCache: 10-slot variable-width (48B EOA / 96B Contract), 512B/bucket
// ============================================================================

/// Size in bytes of one [`AccountCache`] bucket.
pub(crate) const ACCOUNT_BUCKET_BYTES: usize = 512;
/// Number of 48-byte slots per [`AccountCache`] bucket.
pub(crate) const ACCOUNT_SLOTS: usize = 10;

const TAG_EMPTY: u8 = 0;
const TAG_CONT: u8 = 1;

const KIND_NONE: u32 = 0;
const KIND_EOA_SMALL: u32 = 1;
const KIND_EOA_LARGE: u32 = 2;
const KIND_CONTRACT: u32 = 3;

#[inline(always)]
const fn account_tag(hash: u64) -> u8 {
    let t = (hash & 0xFF) as u8;
    if t < 2 {
        t + 2
    } else {
        t
    }
}

#[inline(always)]
const fn account_kind(acc: &Option<Account>) -> u32 {
    match acc {
        None => KIND_NONE,
        Some(a) => {
            if a.bytecode_hash.is_some() {
                KIND_CONTRACT
            } else {
                let limbs = a.balance.as_limbs();
                if (limbs[2] | limbs[3]) == 0 {
                    KIND_EOA_SMALL
                } else {
                    KIND_EOA_LARGE
                }
            }
        }
    }
}

#[repr(C, align(64))]
struct AccountBucket {
    /// Combined lock bit (0), 32-bit seq (1..33), and 31-bit epoch (33..64).
    seq_epoch: AtomicU64,
    /// Bits `0..20`: 2-bit kind per slot `0..10`. Bits `20..24`: FIFO evict hand `0..10`.
    kinds_and_hand: AtomicU32,
    _pad0: [u8; 4],
    tags_lo: AtomicU64,
    tags_hi: AtomicU16,
    _pad1: [u8; 6],
    slots: [[AtomicU64; 6]; ACCOUNT_SLOTS],
}

#[cfg(not(all(feature = "fuzz", dst)))]
const _: () = assert!(size_of::<AccountBucket>() == ACCOUNT_BUCKET_BYTES);

// SAFETY: it holds only atomics and padding, all zero when empty.
unsafe impl EmptyBucket for AccountBucket {
    #[cfg(all(feature = "fuzz", dst))]
    fn empty() -> Self {
        Self {
            seq_epoch: AtomicU64::new(0),
            kinds_and_hand: AtomicU32::new(0),
            _pad0: [0; 4],
            tags_lo: AtomicU64::new(0),
            tags_hi: AtomicU16::new(0),
            _pad1: [0; 6],
            slots: core::array::from_fn(|_| core::array::from_fn(|_| AtomicU64::new(0))),
        }
    }
}

impl AccountBucket {
    #[inline(always)]
    fn kind_at(&self, way: usize) -> u32 {
        (self.kinds_and_hand.load(Ordering::Relaxed) >> (way * 2)) & 3
    }

    #[inline(always)]
    fn set_kind_at(&self, way: usize, kind: u32) {
        let shift = way * 2;
        let cur = self.kinds_and_hand.load(Ordering::Relaxed);
        let next = (cur & !(3u32 << shift)) | ((kind & 3) << shift);
        self.kinds_and_hand.store(next, Ordering::Relaxed);
    }

    #[inline(always)]
    fn evict_hand(&self) -> usize {
        ((self.kinds_and_hand.load(Ordering::Relaxed) >> 20) & 0xF) as usize
    }

    #[inline(always)]
    fn set_evict_hand(&self, hand: usize) {
        let cur = self.kinds_and_hand.load(Ordering::Relaxed);
        let next = (cur & !(0xFu32 << 20)) | (((hand as u32) & 0xF) << 20);
        self.kinds_and_hand.store(next, Ordering::Relaxed);
    }

    #[inline(always)]
    fn addr_matches(&self, way: usize, a0: u64, a1: u64, a2: u32) -> bool {
        let s = &self.slots[way];
        s[0].load(Ordering::Relaxed) == a0 &&
            s[1].load(Ordering::Relaxed) == a1 &&
            (s[2].load(Ordering::Relaxed) as u32) == a2
    }

    #[inline(always)]
    #[expect(clippy::too_many_arguments)]
    fn write_entry(
        &self,
        way: usize,
        tag: u8,
        kind: u32,
        a0: u64,
        a1: u64,
        a2: u32,
        acc: &Option<Account>,
    ) {
        let s = &self.slots[way];
        s[0].store(a0, Ordering::Relaxed);
        s[1].store(a1, Ordering::Relaxed);
        s[2].store(a2 as u64, Ordering::Relaxed);
        match acc {
            None => {}
            Some(a) => {
                let limbs = a.balance.as_limbs();
                s[3].store(a.nonce, Ordering::Relaxed);
                s[4].store(limbs[0], Ordering::Relaxed);
                s[5].store(limbs[1], Ordering::Relaxed);
                if kind >= KIND_EOA_LARGE {
                    let s2 = &self.slots[way + 1];
                    s2[0].store(limbs[2], Ordering::Relaxed);
                    s2[1].store(limbs[3], Ordering::Relaxed);
                    if let Some(ch) = a.bytecode_hash {
                        let (c0, c1, c2, c3) = extract_b256_words(&ch);
                        s2[2].store(c0, Ordering::Relaxed);
                        s2[3].store(c1, Ordering::Relaxed);
                        s2[4].store(c2, Ordering::Relaxed);
                        s2[5].store(c3, Ordering::Relaxed);
                    }
                    set_tag_u8_10(&self.tags_lo, &self.tags_hi, way + 1, TAG_CONT);
                }
            }
        }
        self.set_kind_at(way, kind);
        set_tag_u8_10(&self.tags_lo, &self.tags_hi, way, tag);
    }

    /// Clears whatever entry occupies `slot` (including its partner slot if 2-slot).
    /// Returns `1` if a live entry was evicted, `0` if `slot` was already empty.
    #[inline(always)]
    fn clear_entry_at(&self, slot: usize) -> u64 {
        let t = get_tag_u8_10(&self.tags_lo, &self.tags_hi, slot);
        if t == TAG_EMPTY {
            return 0;
        }
        let head = if t == TAG_CONT { slot - 1 } else { slot };
        let k = self.kind_at(head);
        set_tag_u8_10(&self.tags_lo, &self.tags_hi, head, TAG_EMPTY);
        if k >= KIND_EOA_LARGE && head + 1 < ACCOUNT_SLOTS {
            set_tag_u8_10(&self.tags_lo, &self.tags_hi, head + 1, TAG_EMPTY);
        }
        1
    }
}

/// An account write located in its bucket ahead of the insert (see [`InsertPipeline`]).
#[derive(Clone, Debug, Default)]
pub(crate) struct AccountPrep {
    idx: usize,
    tag: u8,
    a2: u32,
    a0: u64,
    a1: u64,
    acc: Option<Account>,
}

/// Concurrent 10-slot variable-width set-associative account cache.
pub(crate) struct AccountCache {
    buckets: Box<[AccountBucket]>,
    keys: HashKeys,
    /// Current epoch pre-shifted by `EPOCH_SHIFT`.
    epoch: AtomicU64,
}

impl core::fmt::Debug for AccountCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AccountCache").field("capacity", &self.capacity()).finish_non_exhaustive()
    }
}

impl AccountCache {
    pub(crate) fn new(num_buckets: usize) -> Self {
        let num_buckets = num_buckets.max(1);
        let buckets = new_buckets::<AccountBucket>(num_buckets);
        Self { buckets, keys: HashKeys::random(), epoch: AtomicU64::new(EPOCH_STEP) }
    }

    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.buckets.len() * ACCOUNT_SLOTS
    }

    #[inline]
    pub(crate) fn clear(&self) {
        let prev = self.epoch.fetch_add(EPOCH_STEP, Ordering::AcqRel);
        if prev.wrapping_add(EPOCH_STEP) == 0 {
            self.epoch.store(EPOCH_STEP, Ordering::Release);
            for b in &self.buckets {
                let s = lock_seq_epoch(&b.seq_epoch);
                b.seq_epoch.store(next_seq_epoch(s, 0), Ordering::Release);
            }
        }
    }

    #[inline]
    pub(crate) fn get(&self, addr: &Address) -> Option<Option<Account>> {
        let (a0, a1, a2) = extract_addr_words(addr);
        let h = hash_addr_words(&self.keys, a0, a1, a2);
        let idx = fast_range(h, self.buckets.len());
        let tag = account_tag(h);
        self.get_in_bucket(idx, tag, a0, a1, a2)
    }

    #[inline]
    pub(crate) fn insert(&self, addr: &Address, acc: Option<Account>) -> (usize, InsertDelta) {
        let (a0, a1, a2) = extract_addr_words(addr);
        self.insert_with_words(a0, a1, a2, &acc)
    }

    #[inline]
    pub(crate) fn insert_with_words(
        &self,
        a0: u64,
        a1: u64,
        a2: u32,
        acc: &Option<Account>,
    ) -> (usize, InsertDelta) {
        let h = hash_addr_words(&self.keys, a0, a1, a2);
        let idx = fast_range(h, self.buckets.len());
        let tag = account_tag(h);
        let delta = self.insert_in_bucket(idx, tag, a0, a1, a2, acc);
        (idx, delta)
    }

    /// Hashes an account write and prefetches its bucket header, without touching the bucket.
    #[inline]
    pub(crate) fn prepare_with_words(
        &self,
        a0: u64,
        a1: u64,
        a2: u32,
        acc: Option<Account>,
    ) -> AccountPrep {
        let h = hash_addr_words(&self.keys, a0, a1, a2);
        let idx = fast_range(h, self.buckets.len());
        let tag = account_tag(h);
        // SAFETY: `idx < self.buckets.len()` (fast_range).
        let base = unsafe { self.buckets.as_ptr().add(idx) }.cast::<u8>();
        for line in 0..ACCOUNT_BUCKET_BYTES / 64 {
            prefetch_line(base.wrapping_add(line * 64));
        }
        AccountPrep { idx, tag, a2, a0, a1, acc }
    }

    #[inline]
    pub(crate) fn remove(&self, addr: &Address) -> (usize, bool) {
        let (a0, a1, a2) = extract_addr_words(addr);
        let h = hash_addr_words(&self.keys, a0, a1, a2);
        let idx = fast_range(h, self.buckets.len());
        let tag = account_tag(h);
        (idx, self.remove_in_bucket(idx, tag, a0, a1, a2))
    }

    #[inline]
    fn remove_in_bucket(&self, idx: usize, tag: u8, a0: u64, a1: u64, a2: u32) -> bool {
        // SAFETY: `idx < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        let se = lock_seq_epoch(&bucket.seq_epoch);
        let cur_epoch = self.epoch.load(Ordering::Acquire);
        let mut removed = false;
        if (se & EPOCH_MASK) == cur_epoch {
            let mut mask = match_tags_u8_10(&bucket.tags_lo, &bucket.tags_hi, tag);
            while mask != 0 {
                let way = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if bucket.addr_matches(way, a0, a1, a2) {
                    bucket.clear_entry_at(way);
                    removed = true;
                    break;
                }
            }
        }
        bucket.seq_epoch.store(next_seq_epoch(se, se & EPOCH_MASK), Ordering::Release);
        removed
    }

    #[inline]
    pub(crate) fn get_or_try_insert_with<E>(
        &self,
        addr: &Address,
        f: impl FnOnce() -> Result<Option<Account>, E>,
    ) -> Result<(bool, usize, Option<InsertDelta>, Option<Account>), E> {
        let (a0, a1, a2) = extract_addr_words(addr);
        let h = hash_addr_words(&self.keys, a0, a1, a2);
        let idx = fast_range(h, self.buckets.len());
        let tag = account_tag(h);

        if let Some(acc) = self.get_in_bucket(idx, tag, a0, a1, a2) {
            return Ok((true, idx, None, acc));
        }

        let acc = f()?;
        let delta = self.insert_in_bucket(idx, tag, a0, a1, a2, &acc);
        Ok((false, idx, Some(delta), acc))
    }

    #[inline(always)]
    fn get_in_bucket(
        &self,
        idx: usize,
        tag: u8,
        a0: u64,
        a1: u64,
        a2: u32,
    ) -> Option<Option<Account>> {
        // SAFETY: `idx < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        let cur_epoch = self.epoch.load(Ordering::Acquire);

        'retry: loop {
            let se1 = bucket.seq_epoch.load(Ordering::Acquire);
            if ((se1 ^ cur_epoch) & (EPOCH_MASK | 1)) != 0 {
                if (se1 & 1) != 0 {
                    spin_wait();
                    continue;
                }
                return None;
            }

            let mut mask = match_tags_u8_10(&bucket.tags_lo, &bucket.tags_hi, tag);
            if mask == 0 {
                return None;
            }

            while mask != 0 {
                let way = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                if bucket.addr_matches(way, a0, a1, a2) {
                    let kind = bucket.kind_at(way);
                    let result = if kind == KIND_NONE {
                        None
                    } else {
                        let s = &bucket.slots[way];
                        let nonce = s[3].load(Ordering::Relaxed);
                        let b0 = s[4].load(Ordering::Relaxed);
                        let b1 = s[5].load(Ordering::Relaxed);
                        if kind == KIND_EOA_SMALL {
                            Some(Account::new(nonce, U256::from_limbs([b0, b1, 0, 0]), None))
                        } else {
                            if way + 1 >= ACCOUNT_SLOTS {
                                continue 'retry;
                            }
                            let s2 = &bucket.slots[way + 1];
                            let b2 = s2[0].load(Ordering::Relaxed);
                            let b3 = s2[1].load(Ordering::Relaxed);
                            let bytecode_hash = (kind == KIND_CONTRACT).then(|| {
                                let mut bytes = [0u8; 32];
                                for (i, chunk) in
                                    bytes.as_chunks_mut::<8>().0.iter_mut().enumerate()
                                {
                                    chunk.copy_from_slice(
                                        &s2[2 + i].load(Ordering::Relaxed).to_ne_bytes(),
                                    );
                                }
                                B256::new(bytes)
                            });
                            Some(Account::new(
                                nonce,
                                U256::from_limbs([b0, b1, b2, b3]),
                                bytecode_hash,
                            ))
                        }
                    };

                    fence(Ordering::Acquire);
                    if bucket.seq_epoch.load(Ordering::Relaxed) == se1 {
                        return Some(result);
                    }
                    continue 'retry;
                }
            }

            return None;
        }
    }

    #[inline]
    fn insert_in_bucket(
        &self,
        idx: usize,
        tag: u8,
        a0: u64,
        a1: u64,
        a2: u32,
        acc: &Option<Account>,
    ) -> InsertDelta {
        if acc.as_ref().is_some_and(Account::has_extension) {
            // The packed layout has no room for a chain-specific account extension: keep such
            // accounts out of the cache (drop any stale entry) so lookups read them from the
            // database and round-trip the extension exactly.
            let removed = self.remove_in_bucket(idx, tag, a0, a1, a2);
            return InsertDelta { size_delta: -(removed as isize), collisions: 0 };
        }
        // SAFETY: `idx < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        let kind = account_kind(acc);
        let need_two = kind >= KIND_EOA_LARGE;
        let se = lock_seq_epoch(&bucket.seq_epoch);
        let cur_epoch = self.epoch.load(Ordering::Acquire);

        if (se & EPOCH_MASK) != cur_epoch {
            bucket.tags_lo.store(0, Ordering::Relaxed);
            bucket.tags_hi.store(0, Ordering::Relaxed);
            bucket.kinds_and_hand.store(0, Ordering::Relaxed);
            bucket.write_entry(0, tag, kind, a0, a1, a2, acc);
            bucket.set_evict_hand(if need_two { 2 } else { 1 });
            bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
            return InsertDelta::INSERTED_NEW;
        }

        let t0 = bucket.tags_lo.load(Ordering::Relaxed);
        let t1 = bucket.tags_hi.load(Ordering::Relaxed) as u64;

        // Check if address already exists in this bucket.
        let mut was_update = false;
        let mut mask = match_tags_u8_10_raw(t0, t1, tag);
        while mask != 0 {
            let way = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            if bucket.addr_matches(way, a0, a1, a2) {
                let old_two = bucket.kind_at(way) >= KIND_EOA_LARGE;
                if old_two == need_two {
                    bucket.write_entry(way, tag, kind, a0, a1, a2, acc);
                    bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
                    return InsertDelta::UPDATED;
                } else if old_two && !need_two {
                    set_tag_u8_10(&bucket.tags_lo, &bucket.tags_hi, way + 1, TAG_EMPTY);
                    bucket.write_entry(way, tag, kind, a0, a1, a2, acc);
                    bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);
                    return InsertDelta::UPDATED;
                }
                bucket.clear_entry_at(way);
                was_update = true;
                break;
            }
        }

        let empty_mask = if was_update {
            match_tags_u8_10(&bucket.tags_lo, &bucket.tags_hi, TAG_EMPTY)
        } else {
            match_tags_u8_10_raw(t0, t1, TAG_EMPTY)
        };
        let mut evicted = 0u64;

        let target = if need_two {
            let empty_pairs = empty_mask & (empty_mask >> 1) & 0x01FF;
            if empty_pairs != 0 {
                empty_pairs.trailing_zeros() as usize
            } else {
                let mut hand = bucket.evict_hand();
                if hand >= ACCOUNT_SLOTS - 1 {
                    hand = 0;
                }
                if get_tag_u8_10(&bucket.tags_lo, &bucket.tags_hi, hand) == TAG_CONT {
                    hand -= 1;
                }
                evicted += bucket.clear_entry_at(hand);
                evicted += bucket.clear_entry_at(hand + 1);
                let next_hand = hand + 2;
                bucket.set_evict_hand(if next_hand >= ACCOUNT_SLOTS - 1 { 0 } else { next_hand });
                hand
            }
        } else {
            if empty_mask != 0 {
                empty_mask.trailing_zeros() as usize
            } else {
                let mut hand = bucket.evict_hand();
                if hand >= ACCOUNT_SLOTS {
                    hand = 0;
                }
                if get_tag_u8_10(&bucket.tags_lo, &bucket.tags_hi, hand) == TAG_CONT {
                    hand -= 1;
                }
                evicted += bucket.clear_entry_at(hand);
                bucket.set_evict_hand(if hand + 1 >= ACCOUNT_SLOTS { 0 } else { hand + 1 });
                hand
            }
        };

        bucket.write_entry(target, tag, kind, a0, a1, a2, acc);
        bucket.seq_epoch.store(next_seq_epoch(se, cur_epoch), Ordering::Release);

        let base_delta = if was_update { 0 } else { 1 };
        InsertDelta { size_delta: base_delta - evicted as isize, collisions: evicted }
    }
}

impl PipelinedInsert<'_> for AccountCache {
    type Prep = AccountPrep;

    #[inline]
    fn insert_prepared(&self, p: &AccountPrep) -> InsertDelta {
        assert!(p.idx < self.buckets.len());
        self.insert_in_bucket(p.idx, p.tag, p.a0, p.a1, p.a2, &p.acc)
    }
}

// ============================================================================
// CodeCache: 8-way set-associative, 384 bytes/bucket (48 bytes/entry)
// ============================================================================

/// Size in bytes of one 8-way [`CodeCache`] bucket.
pub(crate) const CODE_BUCKET_BYTES: usize = 384;
/// Number of entries per [`CodeCache`] bucket.
pub(crate) const CODE_WAYS: usize = 8;

#[repr(C)]
struct CodeSlot {
    key: UnsafeCell<MaybeUninit<B256>>,
    val: UnsafeCell<MaybeUninit<Bytecode>>,
}

#[repr(C, align(64))]
struct CodeBucket {
    lock: AtomicU8,
    evict_hand: AtomicU8,
    valid_mask: AtomicU8,
    is_some_mask: AtomicU8,
    _pad: [u8; 12],
    tags: [AtomicU64; 2],
    slots: [CodeSlot; CODE_WAYS],
}

#[cfg(not(all(feature = "fuzz", dst)))]
const _: () = assert!(size_of::<CodeBucket>() == CODE_BUCKET_BYTES);

// SAFETY: All accesses to `CodeSlot` `UnsafeCell`s are serialized by `CodeBucket::lock`
// (Acquire/Release), and both `B256` and `Bytecode` are `Send + Sync`.
unsafe impl Send for CodeBucket {}
// SAFETY: See above.
unsafe impl Sync for CodeBucket {}

impl Drop for CodeBucket {
    fn drop(&mut self) {
        let valid = *self.valid_mask.get_mut();
        if valid == 0 {
            return;
        }
        for (way, slot) in self.slots.iter_mut().enumerate() {
            if (valid & (1u8 << way)) != 0 {
                // SAFETY: `&mut self` guarantees exclusive access and bit `way` in `valid_mask`
                // tracks whether `slots[way].val` holds an initialized `Bytecode`.
                unsafe { slot.val.get_mut().assume_init_drop() };
            }
        }
    }
}

// SAFETY: its header atomics are zero when unlocked and empty, and its `MaybeUninit` slots are
// valid uninitialized.
unsafe impl EmptyBucket for CodeBucket {
    #[cfg(all(feature = "fuzz", dst))]
    fn empty() -> Self {
        Self {
            lock: AtomicU8::new(0),
            evict_hand: AtomicU8::new(0),
            valid_mask: AtomicU8::new(0),
            is_some_mask: AtomicU8::new(0),
            _pad: [0; 12],
            tags: core::array::from_fn(|_| AtomicU64::new(0)),
            slots: core::array::from_fn(|_| CodeSlot {
                key: UnsafeCell::new(MaybeUninit::uninit()),
                val: UnsafeCell::new(MaybeUninit::uninit()),
            }),
        }
    }
}

impl CodeBucket {
    #[inline(always)]
    fn lock(&self) {
        while self.lock.compare_exchange_weak(0, 1, Ordering::Acquire, Ordering::Relaxed).is_err() {
            while self.lock.load(Ordering::Relaxed) != 0 {
                spin_wait();
            }
        }
    }

    #[inline(always)]
    fn unlock(&self) {
        self.lock.store(0, Ordering::Release);
    }

    /// Writes `(key, code)` into `way`, dropping any previously initialized `Bytecode` there.
    ///
    /// # Safety
    /// Caller must hold `self.lock`.
    #[inline(always)]
    unsafe fn write_slot(&self, way: usize, tag: u16, key: B256, code: Option<Bytecode>) {
        let bit = 1u8 << way;
        let valid = self.valid_mask.load(Ordering::Relaxed);
        let slot = &self.slots[way];
        if (valid & bit) != 0 {
            // SAFETY: Caller holds `self.lock` and `valid & bit != 0` means `val` is initialized.
            unsafe { (*slot.val.get()).assume_init_drop() };
        }
        // SAFETY: Caller holds `self.lock`.
        unsafe { (*slot.key.get()).write(key) };
        match code {
            Some(bc) => {
                // SAFETY: Caller holds `self.lock`.
                unsafe { (*slot.val.get()).write(bc) };
                self.valid_mask.store(valid | bit, Ordering::Relaxed);
                let is_some = self.is_some_mask.load(Ordering::Relaxed);
                self.is_some_mask.store(is_some | bit, Ordering::Relaxed);
            }
            None => {
                self.valid_mask.store(valid & !bit, Ordering::Relaxed);
                let is_some = self.is_some_mask.load(Ordering::Relaxed);
                self.is_some_mask.store(is_some & !bit, Ordering::Relaxed);
            }
        }
        set_tag_u16_8(&self.tags, way, tag);
    }
}

/// Concurrent 8-way set-associative bytecode cache (never cleared; `keccak256(code) => code`).
pub(crate) struct CodeCache {
    buckets: Box<[CodeBucket]>,
    keys: HashKeys,
}

impl core::fmt::Debug for CodeCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CodeCache").field("capacity", &self.capacity()).finish_non_exhaustive()
    }
}

impl CodeCache {
    pub(crate) fn new(num_buckets: usize) -> Self {
        let num_buckets = num_buckets.max(1);
        let buckets = new_buckets::<CodeBucket>(num_buckets);
        Self { buckets, keys: HashKeys::random() }
    }

    #[inline]
    pub(crate) fn capacity(&self) -> usize {
        self.buckets.len() * CODE_WAYS
    }

    #[inline]
    pub(crate) fn get(&self, key: &B256) -> Option<Option<Bytecode>> {
        let (s0, s1, s2, s3) = extract_b256_words(key);
        let h = hash_b256_words(&self.keys, s0, s1, s2, s3);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };
        self.get_in_bucket(idx, tag, key)
    }

    #[inline]
    pub(crate) fn insert(&self, key: B256, code: Option<Bytecode>) -> (usize, InsertDelta) {
        let (s0, s1, s2, s3) = extract_b256_words(&key);
        let h = hash_b256_words(&self.keys, s0, s1, s2, s3);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };
        let delta = self.insert_in_bucket(idx, tag, key, code);
        (idx, delta)
    }

    #[inline]
    pub(crate) fn get_or_try_insert_with<E>(
        &self,
        key: B256,
        f: impl FnOnce() -> Result<Option<Bytecode>, E>,
    ) -> Result<(bool, usize, Option<InsertDelta>, Option<Bytecode>), E> {
        let (s0, s1, s2, s3) = extract_b256_words(&key);
        let h = hash_b256_words(&self.keys, s0, s1, s2, s3);
        let idx = fast_range(h, self.buckets.len());
        let tag = {
            let t = h as u16;
            if t == 0 {
                1
            } else {
                t
            }
        };

        if let Some(code) = self.get_in_bucket(idx, tag, &key) {
            return Ok((true, idx, None, code));
        }

        let code = f()?;
        let delta = self.insert_in_bucket(idx, tag, key, code.clone());
        Ok((false, idx, Some(delta), code))
    }

    #[inline]
    fn get_in_bucket(&self, idx: usize, tag: u16, key: &B256) -> Option<Option<Bytecode>> {
        // SAFETY: `idx < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        if match_tags_u16_8(&bucket.tags, tag) == 0 {
            return None;
        }

        bucket.lock();
        let mut mask = match_tags_u16_8(&bucket.tags, tag);
        let mut found = None;
        while mask != 0 {
            let way = (mask.trailing_zeros() >> 1) as usize;
            mask &= mask - 1;
            // SAFETY: We hold `bucket.lock` and a non-zero tag means `key` is initialized.
            let stored_key = unsafe { (*bucket.slots[way].key.get()).assume_init_ref() };
            if stored_key == key {
                let bit = 1u8 << way;
                let code = ((bucket.is_some_mask.load(Ordering::Relaxed) & bit) != 0).then(|| {
                    // SAFETY: We hold `bucket.lock` and `is_some_mask & bit != 0` means `val` is
                    // initialized.
                    unsafe { (*bucket.slots[way].val.get()).assume_init_ref().clone() }
                });
                found = Some(code);
                break;
            }
        }
        bucket.unlock();
        found
    }

    #[inline]
    fn insert_in_bucket(
        &self,
        idx: usize,
        tag: u16,
        key: B256,
        code: Option<Bytecode>,
    ) -> InsertDelta {
        // SAFETY: `idx < self.buckets.len()`.
        let bucket = unsafe { self.buckets.get_unchecked(idx) };
        bucket.lock();

        let t0 = bucket.tags[0].load(Ordering::Relaxed);
        let t1 = bucket.tags[1].load(Ordering::Relaxed);

        let mut mask = match_tags_u16_8_raw(t0, t1, tag);
        while mask != 0 {
            let way = (mask.trailing_zeros() >> 1) as usize;
            mask &= mask - 1;
            // SAFETY: We hold `bucket.lock` and non-zero tag means `key` is initialized.
            let stored_key = unsafe { (*bucket.slots[way].key.get()).assume_init_ref() };
            if *stored_key == key {
                // SAFETY: We hold `bucket.lock`.
                unsafe { bucket.write_slot(way, tag, key, code) };
                bucket.unlock();
                return InsertDelta::UPDATED;
            }
        }

        let empty_mask = match_tags_u16_8_raw(t0, t1, 0);
        if empty_mask != 0 {
            let way = (empty_mask.trailing_zeros() >> 1) as usize;
            // SAFETY: We hold `bucket.lock`.
            unsafe { bucket.write_slot(way, tag, key, code) };
            bucket.unlock();
            return InsertDelta::INSERTED_NEW;
        }

        let victim = (bucket.evict_hand.load(Ordering::Relaxed) as usize) & 7;
        bucket.evict_hand.store(((victim + 1) & 7) as u8, Ordering::Relaxed);
        // SAFETY: We hold `bucket.lock`.
        unsafe { bucket.write_slot(victim, tag, key, code) };
        bucket.unlock();
        InsertDelta::EVICTED_ONE
    }
}
