//! Batched Keccak-256 hashing of many independent inputs.
//!
//! Keccak-f\[1600\] operates on 25 64-bit words, so one 512-bit vector register can hold the same
//! word of eight independent states. On `x86_64` with the `std` feature this module selects
//! AVX-512F (8 hashes per permutation) or AVX2 (4 hashes per permutation) at runtime, and uses
//! scalar [`keccak256`] on every other target, in `no_std` builds and for leftover single inputs.
//! Results are always identical to [`keccak256`].
//!
//! - [`keccak256_batch`] and [`keccak256_batch_into`] hash a slice of inputs of any length.
//! - [`keccak256_batch_with`] hashes a stream of items by a key derived from each item and hands
//!   every item back with its hash, in input order, without collecting the items first.
//! - [`KeccakBatcher`] is the low-level streaming hasher the others are built on: it buckets tagged
//!   inputs by block count and reports hashes as batches fill up, in no particular order.
//! - [`KeccakBackend`] selects the implementation; tests and benchmarks can force one.

use alloc::vec::Vec;
use alloy_primitives::{keccak256, B256};
use core::mem::MaybeUninit;

/// Keccak-256 rate in bytes (1088 bits): the size of one absorbed block.
///
/// An input of `n` bytes takes `n / KECCAK256_RATE + 1` permutations.
pub const KECCAK256_RATE: usize = 136;
/// Keccak-256 rate in bytes.
const RATE_BYTES: usize = KECCAK256_RATE;
/// Keccak-256 rate in 64-bit words.
const RATE_WORDS: usize = RATE_BYTES / 8;
/// Maximum SIMD batch width (AVX-512F processes 8 64-bit lanes simultaneously).
const MAX_WIDTH: usize = 8;

/// Keccak-f[1600] 24 round constants.
#[cfg(all(feature = "std", target_arch = "x86_64"))]
const RC: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

#[cfg(all(feature = "std", target_arch = "x86_64"))]
mod mb;

/// Keccak-256 implementation used by the batch hashers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeccakBackend {
    /// One input at a time with [`keccak256`]. Always supported.
    Scalar,
    /// 4 inputs per permutation with AVX2 (`x86_64` with `std` only).
    Avx2,
    /// 8 inputs per permutation with AVX-512F, BW and VL (`x86_64` with `std` only).
    Avx512,
}

/// Backend chosen by [`KeccakBackend::detect`]: `0` until first use, otherwise
/// [`KeccakBackend::to_u8`].
#[cfg(all(feature = "std", target_arch = "x86_64"))]
static SELECTED: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(0);

impl KeccakBackend {
    /// Every backend, slowest first.
    pub const ALL: [Self; 3] = [Self::Scalar, Self::Avx2, Self::Avx512];

    /// Returns whether this backend can run on the current CPU and build.
    #[inline]
    pub fn is_supported(self) -> bool {
        match self {
            Self::Scalar => true,
            #[cfg(all(feature = "std", target_arch = "x86_64"))]
            Self::Avx2 => std::arch::is_x86_feature_detected!("avx2"),
            #[cfg(all(feature = "std", target_arch = "x86_64"))]
            Self::Avx512 => {
                std::arch::is_x86_feature_detected!("avx512f") &&
                    std::arch::is_x86_feature_detected!("avx512vl") &&
                    std::arch::is_x86_feature_detected!("avx512bw")
            }
            #[cfg(not(all(feature = "std", target_arch = "x86_64")))]
            Self::Avx2 | Self::Avx512 => false,
        }
    }

    /// Returns the fastest supported backend, or the one set with [`Self::set_override`].
    ///
    /// Detection runs once per process; later calls are a single relaxed atomic load.
    #[inline]
    pub fn detect() -> Self {
        #[cfg(all(feature = "std", target_arch = "x86_64"))]
        {
            use core::sync::atomic::Ordering;
            match Self::from_u8(SELECTED.load(Ordering::Relaxed)) {
                Some(backend) => backend,
                None => {
                    let fastest = Self::fastest_supported();
                    // Keep an override that raced with this first detection.
                    match SELECTED.compare_exchange(
                        0,
                        fastest.to_u8(),
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    ) {
                        Ok(_) => fastest,
                        Err(current) => Self::from_u8(current).unwrap_or(fastest),
                    }
                }
            }
        }
        #[cfg(not(all(feature = "std", target_arch = "x86_64")))]
        {
            Self::Scalar
        }
    }

    /// Makes [`Self::detect`] return `backend` for the rest of the process, or the fastest
    /// supported backend again with `None`.
    ///
    /// This changes every batch hasher in the process that has not been created yet, so it is
    /// meant for benchmarks and tools comparing backends. Tests should pass a backend explicitly
    /// instead, for example with [`KeccakBatcher::with_backend`].
    ///
    /// # Panics
    ///
    /// Panics if `backend` is not supported on this CPU.
    pub fn set_override(backend: Option<Self>) {
        if let Some(backend) = backend {
            assert!(backend.is_supported(), "keccak backend {backend:?} is not supported");
        }
        #[cfg(all(feature = "std", target_arch = "x86_64"))]
        SELECTED.store(
            backend.unwrap_or_else(Self::fastest_supported).to_u8(),
            core::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Returns the number of inputs this backend hashes per permutation.
    #[inline]
    pub const fn width(self) -> usize {
        match self {
            Self::Scalar => 1,
            Self::Avx2 => 4,
            Self::Avx512 => 8,
        }
    }

    #[cfg(all(feature = "std", target_arch = "x86_64"))]
    fn fastest_supported() -> Self {
        if Self::Avx512.is_supported() {
            Self::Avx512
        } else if Self::Avx2.is_supported() {
            Self::Avx2
        } else {
            Self::Scalar
        }
    }

    #[cfg(all(feature = "std", target_arch = "x86_64"))]
    const fn to_u8(self) -> u8 {
        match self {
            Self::Scalar => 1,
            Self::Avx2 => 2,
            Self::Avx512 => 3,
        }
    }

    #[cfg(all(feature = "std", target_arch = "x86_64"))]
    const fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Scalar),
            2 => Some(Self::Avx2),
            3 => Some(Self::Avx512),
            _ => None,
        }
    }

    /// Hashes every input into the matching element of `out` with this backend.
    ///
    /// See [`keccak256_batch_into`].
    ///
    /// # Panics
    ///
    /// Panics if the backend is not supported or `inputs` and `out` differ in length.
    pub fn keccak256_batch_into<T: AsRef<[u8]>>(self, inputs: &[T], out: &mut [B256]) {
        assert!(self.is_supported(), "keccak backend {self:?} is not supported");
        batch_into(self, inputs, out);
    }

    /// Hashes each item's key with this backend and calls `f` with the item and the hash, in input
    /// order.
    ///
    /// See [`keccak256_batch_with`].
    ///
    /// # Panics
    ///
    /// Panics if the backend is not supported.
    pub fn keccak256_batch_with<I, K>(
        self,
        items: I,
        key: impl FnMut(&I::Item) -> K,
        f: impl FnMut(I::Item, B256),
    ) where
        I: IntoIterator,
        K: AsRef<[u8]>,
    {
        assert!(self.is_supported(), "keccak backend {self:?} is not supported");
        batch_with(self, items, key, f);
    }
}

/// Returns `keccak256` of every input, in order.
///
/// Inputs may have any length and may differ in length; inputs shorter than 4 blocks
/// (`4 * KECCAK256_RATE` bytes) are hashed several at a time when the CPU supports it.
#[inline]
pub fn keccak256_batch<T: AsRef<[u8]>>(inputs: &[T]) -> Vec<B256> {
    let mut out = alloc::vec![B256::ZERO; inputs.len()];
    batch_into(KeccakBackend::detect(), inputs, &mut out);
    out
}

/// Writes `keccak256(inputs[i])` to `out[i]` for every `i`. See [`keccak256_batch`].
///
/// # Panics
///
/// Panics if `inputs` and `out` differ in length.
#[inline]
pub fn keccak256_batch_into<T: AsRef<[u8]>>(inputs: &[T], out: &mut [B256]) {
    batch_into(KeccakBackend::detect(), inputs, out);
}

/// Hashes the key of each item and calls `f` with the item and `keccak256(key)`, in input
/// order.
///
/// Items are buffered a few at a time (up to the backend's width), so `key` may be called for
/// up to seven items ahead of the `f` call for the first of them. Use this instead of a loop
/// over [`keccak256`] when hashing many independent keys, such as addresses or storage slots.
#[inline]
pub fn keccak256_batch_with<I, K>(
    items: I,
    key: impl FnMut(&I::Item) -> K,
    f: impl FnMut(I::Item, B256),
) where
    I: IntoIterator,
    K: AsRef<[u8]>,
{
    batch_with(KeccakBackend::detect(), items, key, f);
}

/// [`keccak256_batch_into`] for a supported `backend`.
#[inline]
fn batch_into<T: AsRef<[u8]>>(backend: KeccakBackend, inputs: &[T], out: &mut [B256]) {
    assert_eq!(inputs.len(), out.len(), "keccak256_batch_into: length mismatch");
    if backend == KeccakBackend::Scalar || inputs.len() < 2 {
        for (input, out) in inputs.iter().zip(out.iter_mut()) {
            *out = keccak256(input.as_ref());
        }
        return;
    }
    #[cfg(all(feature = "std", target_arch = "x86_64"))]
    // SAFETY: the caller passes a supported backend.
    unsafe {
        hash_simd(backend, inputs, out)
    };
    #[cfg(not(all(feature = "std", target_arch = "x86_64")))]
    unreachable!("only the scalar backend is supported");
}

/// Hashes every `inputs[i]` into `out[i]` with a SIMD backend, refilling each lane as soon as its
/// message is done.
///
/// # Safety
///
/// `backend` must be a SIMD backend supported on this CPU.
#[cfg(all(feature = "std", target_arch = "x86_64"))]
#[inline]
unsafe fn hash_simd<T: AsRef<[u8]>>(backend: KeccakBackend, inputs: &[T], out: &mut [B256]) {
    debug_assert_eq!(inputs.len(), out.len());
    // SAFETY: the caller guarantees the backend's CPU features.
    unsafe {
        match backend {
            // Four or fewer messages fill a 256-bit permutation, which is cheaper than a half-empty
            // 512-bit one.
            KeccakBackend::Avx512 if inputs.len() <= 4 => {
                mb::run::<4, T>(inputs, out, mb::perm_avx512vl4)
            }
            KeccakBackend::Avx512 => mb::run_avx512(inputs, out),
            KeccakBackend::Avx2 => mb::run::<4, T>(inputs, out, mb::perm_avx2),
            KeccakBackend::Scalar => unreachable!("not a SIMD backend"),
        }
    }
}

/// [`keccak256_batch_with`] for a supported `backend`.
#[inline]
fn batch_with<I, K>(
    backend: KeccakBackend,
    items: I,
    mut key: impl FnMut(&I::Item) -> K,
    mut f: impl FnMut(I::Item, B256),
) where
    I: IntoIterator,
    K: AsRef<[u8]>,
{
    let width = backend.width();
    let mut items = items.into_iter();
    // A single key is cheaper to hash directly than to stage for a batch.
    if width == 1 || items.size_hint().1.is_some_and(|max| max < 2) {
        for item in items {
            let hash = keccak256(key(&item));
            f(item, hash);
        }
        return;
    }

    let mut batcher = KeccakBatcher::<u8>::new_unchecked(backend);
    let mut pending = Pending::<I::Item>::new();
    let mut hashes = [B256::ZERO; MAX_WIDTH];
    loop {
        while pending.len < width {
            let Some(item) = items.next() else { break };
            let lane = pending.len as u8;
            batcher.push(key(&item).as_ref(), lane, &mut |lane, hash| hashes[lane as usize] = hash);
            pending.push(item);
        }
        if pending.len == 0 {
            break;
        }
        let full = pending.len == width;
        batcher.flush(&mut |lane, hash| hashes[lane as usize] = hash);
        pending.drain(|lane, item| f(item, hashes[lane]));
        if !full {
            break;
        }
    }
}

/// Up to [`MAX_WIDTH`] items waiting for their hashes, in input order.
///
/// `items[head..len]` are initialized and owned by this buffer.
struct Pending<T> {
    items: [MaybeUninit<T>; MAX_WIDTH],
    head: usize,
    len: usize,
}

impl<T> Pending<T> {
    #[inline]
    const fn new() -> Self {
        Self { items: [const { MaybeUninit::uninit() }; MAX_WIDTH], head: 0, len: 0 }
    }

    #[inline]
    fn push(&mut self, item: T) {
        debug_assert_eq!(self.head, 0);
        assert!(self.len < MAX_WIDTH);
        self.items[self.len].write(item);
        self.len += 1;
    }

    /// Moves every item out in order, calling `f` with its index and the item.
    #[inline]
    fn drain(&mut self, mut f: impl FnMut(usize, T)) {
        while self.head < self.len {
            let i = self.head;
            // SAFETY: `items[i]` is initialized since `head <= i < len`; advancing `head` before
            // calling `f` hands ownership out exactly once, even if `f` panics.
            let item = unsafe { self.items[i].assume_init_read() };
            self.head = i + 1;
            f(i, item);
        }
        self.head = 0;
        self.len = 0;
    }
}

impl<T> Drop for Pending<T> {
    fn drop(&mut self) {
        for slot in &mut self.items[self.head..self.len] {
            // SAFETY: `items[head..len]` are initialized and owned by `self`.
            unsafe { slot.assume_init_drop() };
        }
    }
}

/// Fixed-block-count bucket holding up to `MAX_WIDTH` padded Keccak-256 messages.
#[repr(C, align(64))]
struct Bucket<T: Copy, const WORDS: usize> {
    blocks: [MaybeUninit<[u64; WORDS]>; MAX_WIDTH],
    tags: [MaybeUninit<T>; MAX_WIDTH],
    /// Original unpadded byte lengths (used for the short-message fast path and scalar fallback).
    raw_lens: [u16; MAX_WIDTH],
    len: usize,
    max_raw_len: usize,
}

impl<T: Copy, const WORDS: usize> Bucket<T, WORDS> {
    #[inline]
    const fn new() -> Self {
        Self {
            blocks: [MaybeUninit::uninit(); MAX_WIDTH],
            tags: [MaybeUninit::uninit(); MAX_WIDTH],
            raw_lens: [0u16; MAX_WIDTH],
            len: 0,
            max_raw_len: 0,
        }
    }

    #[inline]
    const fn slot_mut_bytes(&mut self, idx: usize) -> *mut u8 {
        self.blocks[idx].as_mut_ptr().cast::<u8>()
    }

    /// Copies `msg` into the next slot with Keccak-256 domain padding (`0x01` ... `0x80`).
    #[inline]
    fn push_padded(&mut self, msg: &[u8], tag: T) -> usize {
        let slot = self.len;
        let total_bytes = WORDS * 8;
        debug_assert!(msg.len() >= total_bytes - RATE_BYTES && msg.len() < total_bytes);
        debug_assert!(slot < MAX_WIDTH);

        let dst_ptr = self.slot_mut_bytes(slot);
        // SAFETY: self.blocks[slot] has size total_bytes == WORDS * 8 >= RATE_BYTES.
        // Zeroing the final RATE_BYTES (compile-time constant 136 bytes -> inline SIMD stores,
        // no memset call) followed by copying msg (which covers at least 0..total_bytes -
        // RATE_BYTES) initializes every byte in 0..total_bytes without overlap.
        unsafe {
            core::ptr::write_bytes(dst_ptr.add(total_bytes - RATE_BYTES), 0, RATE_BYTES);
            core::ptr::copy_nonoverlapping(msg.as_ptr(), dst_ptr, msg.len());
            *dst_ptr.add(msg.len()) = 0x01;
            *dst_ptr.add(total_bytes - 1) |= 0x80;
        }

        self.tags[slot].write(tag);
        self.raw_lens[slot] = msg.len() as u16;
        if msg.len() > self.max_raw_len {
            self.max_raw_len = msg.len();
        }
        self.len = slot + 1;
        self.len
    }

    #[inline]
    const fn clear(&mut self) {
        self.len = 0;
        self.max_raw_len = 0;
    }

    #[inline]
    fn tag(&self, idx: usize) -> T {
        debug_assert!(idx < self.len);
        // SAFETY: `self.tags[0..self.len]` are initialized by `push_padded`.
        unsafe { self.tags[idx].assume_init() }
    }

    #[inline]
    fn raw_bytes(&self, idx: usize) -> &[u8] {
        debug_assert!(idx < self.len);
        let ptr = self.blocks[idx].as_ptr().cast::<u8>();
        let len = self.raw_lens[idx] as usize;
        // SAFETY: `self.blocks[idx]` contains the unpadded message bytes in `0..len`.
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }

    /// Hashes a full bucket (`self.len == backend.width()`) and reports every hash.
    #[inline]
    fn flush_full<const BLOCKS: usize>(
        &mut self,
        backend: KeccakBackend,
        on_hash: &mut impl FnMut(T, B256),
    ) {
        #[cfg(not(all(feature = "std", target_arch = "x86_64")))]
        {
            let _ = (backend, on_hash);
            unreachable!("only SIMD backends fill a bucket")
        }
        #[cfg(all(feature = "std", target_arch = "x86_64"))]
        {
            let width = backend.width();
            debug_assert_eq!(WORDS, BLOCKS * RATE_WORDS);
            debug_assert_eq!(self.len, width);
            let mut out = [B256::ZERO; MAX_WIDTH];
            match backend {
                KeccakBackend::Avx512 => {
                    // SAFETY: the backend is only used once `avx512f` support was checked, and all
                    // 8 slots were initialized by `push_padded` (or `KeccakBatcher::push_with`).
                    unsafe {
                        if BLOCKS == 1 && self.max_raw_len < 64 {
                            avx512::keccak_1block_short_x8(self.blocks.as_ptr().cast(), &mut out);
                        } else {
                            avx512::keccak_uniform_x8::<BLOCKS, WORDS>(
                                self.blocks.as_ptr().cast(),
                                &mut out,
                            );
                        }
                    }
                }
                KeccakBackend::Avx2 => {
                    // SAFETY: the backend is only used once `avx2` support was checked, and the
                    // first 4 slots were initialized.
                    unsafe {
                        avx2::keccak_uniform_x4::<BLOCKS, WORDS>(
                            self.blocks.as_ptr().cast(),
                            &mut out,
                        );
                    }
                }
                KeccakBackend::Scalar => unreachable!("scalar backend never fills a bucket"),
            }
            for (i, hash) in out.into_iter().take(width).enumerate() {
                on_hash(self.tag(i), hash);
            }
            self.clear();
        }
    }
}

/// Batched Keccak-256 hasher for a stream of independent tagged inputs.
///
/// Inputs are bucketed by Keccak block count (1..=4 blocks, up to 543 bytes) and hashed as soon
/// as a bucket holds one SIMD batch; [`Self::flush`] hashes whatever is left, refilling each
/// SIMD lane with the next message as soon as its current one is done. Longer inputs, and every
/// input with the scalar backend, are hashed immediately with [`keccak256`].
///
/// Hashes are reported through the `on_hash` callback together with the input's tag, in no
/// particular order. Every pushed input is reported exactly once, at the latest by the next
/// [`Self::flush`].
pub struct KeccakBatcher<T: Copy> {
    backend: KeccakBackend,
    b1: Bucket<T, { RATE_WORDS }>,
    b2: Bucket<T, { RATE_WORDS * 2 }>,
    b3: Bucket<T, { RATE_WORDS * 3 }>,
    b4: Bucket<T, { RATE_WORDS * 4 }>,
}

impl<T: Copy> core::fmt::Debug for KeccakBatcher<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("KeccakBatcher")
            .field("backend", &self.backend)
            .field("pending", &(self.b1.len + self.b2.len + self.b3.len + self.b4.len))
            .finish()
    }
}

impl<T: Copy> Default for KeccakBatcher<T> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Copy> KeccakBatcher<T> {
    /// Creates a new batcher using [`KeccakBackend::detect`].
    #[inline]
    pub fn new() -> Self {
        Self::new_unchecked(KeccakBackend::detect())
    }

    /// Creates a new batcher using `backend`.
    ///
    /// # Panics
    ///
    /// Panics if `backend` is not supported on this CPU.
    #[inline]
    pub fn with_backend(backend: KeccakBackend) -> Self {
        assert!(backend.is_supported(), "keccak backend {backend:?} is not supported");
        Self::new_unchecked(backend)
    }

    /// Creates a new batcher for a backend that is known to be supported.
    #[inline]
    const fn new_unchecked(backend: KeccakBackend) -> Self {
        Self { backend, b1: Bucket::new(), b2: Bucket::new(), b3: Bucket::new(), b4: Bucket::new() }
    }

    /// Returns the backend this batcher hashes with.
    #[inline]
    pub const fn backend(&self) -> KeccakBackend {
        self.backend
    }

    /// Enqueues `msg` for Keccak-256 hashing. May immediately invoke `on_hash` for completed
    /// batches (or directly for messages of 4 Keccak blocks or more, and with the scalar backend).
    #[inline]
    pub fn push(&mut self, msg: &[u8], tag: T, on_hash: &mut impl FnMut(T, B256)) {
        if self.backend == KeccakBackend::Scalar {
            on_hash(tag, keccak256(msg));
            return;
        }

        let width = self.backend.width();
        let len = msg.len();
        if len < RATE_BYTES {
            if self.b1.push_padded(msg, tag) == width {
                self.b1.flush_full::<1>(self.backend, on_hash);
            }
        } else if len < RATE_BYTES * 2 {
            if self.b2.push_padded(msg, tag) == width {
                self.b2.flush_full::<2>(self.backend, on_hash);
            }
        } else if len < RATE_BYTES * 3 {
            if self.b3.push_padded(msg, tag) == width {
                self.b3.flush_full::<3>(self.backend, on_hash);
            }
        } else if len < RATE_BYTES * 4 {
            if self.b4.push_padded(msg, tag) == width {
                self.b4.flush_full::<4>(self.backend, on_hash);
            }
        } else {
            on_hash(tag, keccak256(msg));
        }
    }

    /// Encodes a message shorter than [`KECCAK256_RATE`] in place and enqueues it, saving the copy
    /// [`Self::push`] makes.
    ///
    /// `encode` receives a zeroed buffer, writes the message to its start and returns its length,
    /// leaving every byte after it zero. Returning `None` enqueues nothing, for example when the
    /// encoded message turns out not to need a hash.
    ///
    /// # Panics
    ///
    /// Panics if the returned length is not below [`KECCAK256_RATE`].
    #[inline]
    pub fn push_with(
        &mut self,
        tag: T,
        encode: impl FnOnce(&mut [u8; KECCAK256_RATE]) -> Option<usize>,
        on_hash: &mut impl FnMut(T, B256),
    ) {
        let slot = self.b1.len;
        // Full buckets are flushed as soon as they fill up.
        debug_assert!(slot < self.backend.width().max(1));
        let dst_ptr = self.b1.slot_mut_bytes(slot);
        // SAFETY: `self.b1.blocks[slot]` is `RATE_BYTES` bytes long and suitably aligned for bytes;
        // zeroing it first makes every byte initialized before it is borrowed as a byte array.
        let buf = unsafe {
            core::ptr::write_bytes(dst_ptr, 0, RATE_BYTES);
            &mut *dst_ptr.cast::<[u8; RATE_BYTES]>()
        };
        let Some(len) = encode(buf) else { return };
        assert!(len < RATE_BYTES, "message does not fit in one block");
        debug_assert!(buf[len..].iter().all(|&b| b == 0), "bytes after the message must be zero");

        if self.backend == KeccakBackend::Scalar {
            on_hash(tag, keccak256(&buf[..len]));
            return;
        }

        buf[len] = 0x01;
        buf[RATE_BYTES - 1] |= 0x80;
        self.b1.tags[slot].write(tag);
        self.b1.raw_lens[slot] = len as u16;
        if len > self.b1.max_raw_len {
            self.b1.max_raw_len = len;
        }
        self.b1.len = slot + 1;
        if self.b1.len == self.backend.width() {
            self.b1.flush_full::<1>(self.backend, on_hash);
        }
    }

    /// Hashes every queued message and reports it through `on_hash`, feeding them longest-first
    /// through SIMD lanes that are refilled as soon as a message is done.
    pub fn flush(&mut self, on_hash: &mut impl FnMut(T, B256)) {
        let total = self.b1.len + self.b2.len + self.b3.len + self.b4.len;
        if total == 0 {
            return;
        }

        // Single remaining item: scalar keccak avoids SIMD setup overhead.
        if total == 1 {
            if self.b1.len == 1 {
                on_hash(self.b1.tag(0), keccak256(self.b1.raw_bytes(0)));
                self.b1.clear();
            } else if self.b2.len == 1 {
                on_hash(self.b2.tag(0), keccak256(self.b2.raw_bytes(0)));
                self.b2.clear();
            } else if self.b3.len == 1 {
                on_hash(self.b3.tag(0), keccak256(self.b3.raw_bytes(0)));
                self.b3.clear();
            } else {
                on_hash(self.b4.tag(0), keccak256(self.b4.raw_bytes(0)));
                self.b4.clear();
            }
            return;
        }

        #[cfg(all(feature = "std", target_arch = "x86_64"))]
        {
            // At most `width - 1` messages are left in each bucket.
            const MAX_PENDING: usize = (MAX_WIDTH - 1) * 4;
            let mut msgs: [&[u8]; MAX_PENDING] = [&[]; MAX_PENDING];
            let mut tags = [MaybeUninit::<T>::uninit(); MAX_PENDING];
            let mut n = 0usize;
            for i in 0..self.b1.len {
                msgs[n] = self.b1.raw_bytes(i);
                tags[n].write(self.b1.tag(i));
                n += 1;
            }
            for i in 0..self.b2.len {
                msgs[n] = self.b2.raw_bytes(i);
                tags[n].write(self.b2.tag(i));
                n += 1;
            }
            for i in 0..self.b3.len {
                msgs[n] = self.b3.raw_bytes(i);
                tags[n].write(self.b3.tag(i));
                n += 1;
            }
            for i in 0..self.b4.len {
                msgs[n] = self.b4.raw_bytes(i);
                tags[n].write(self.b4.tag(i));
                n += 1;
            }

            let mut out = [B256::ZERO; MAX_PENDING];
            // SAFETY: a batcher only holds a SIMD backend that is supported on this CPU.
            unsafe { hash_simd(self.backend, &msgs[..n], &mut out[..n]) };
            for (tag, hash) in tags[..n].iter().zip(out) {
                // SAFETY: `tags[..n]` were initialized above.
                on_hash(unsafe { tag.assume_init() }, hash);
            }

            self.b1.clear();
            self.b2.clear();
            self.b3.clear();
            self.b4.clear();
        }
        #[cfg(not(all(feature = "std", target_arch = "x86_64")))]
        unreachable!("scalar backend never queues messages");
    }
}

#[cfg(all(feature = "std", target_arch = "x86_64"))]
mod avx512 {
    use super::{
        mb::{keccak_round_rmd, perm8_body},
        RATE_WORDS, RC,
    };
    use alloy_primitives::B256;
    use core::arch::x86_64::*;

    /// 8-way Keccak-f[1600] permutation using AVX-512F `vprolq` and `vpternlogq`.
    #[target_feature(enable = "avx512f")]
    #[inline]
    fn keccak_f1600_x8(a: &mut [__m512i; 25]) {
        perm8_body!(a);
    }

    /// Transposes an 8x8 matrix of 64-bit words from 8 message rows into 8 SIMD word columns.
    #[target_feature(enable = "avx512f")]
    #[inline]
    fn transpose_8x8(r: [__m512i; 8]) -> [__m512i; 8] {
        let t0 = _mm512_unpacklo_epi64(r[0], r[1]);
        let t1 = _mm512_unpackhi_epi64(r[0], r[1]);
        let t2 = _mm512_unpacklo_epi64(r[2], r[3]);
        let t3 = _mm512_unpackhi_epi64(r[2], r[3]);
        let t4 = _mm512_unpacklo_epi64(r[4], r[5]);
        let t5 = _mm512_unpackhi_epi64(r[4], r[5]);
        let t6 = _mm512_unpacklo_epi64(r[6], r[7]);
        let t7 = _mm512_unpackhi_epi64(r[6], r[7]);

        let u0 = _mm512_shuffle_i64x2::<0x44>(t0, t2);
        let u2 = _mm512_shuffle_i64x2::<0xEE>(t0, t2);
        let u4 = _mm512_shuffle_i64x2::<0x44>(t4, t6);
        let u6 = _mm512_shuffle_i64x2::<0xEE>(t4, t6);

        let u1 = _mm512_shuffle_i64x2::<0x44>(t1, t3);
        let u3 = _mm512_shuffle_i64x2::<0xEE>(t1, t3);
        let u5 = _mm512_shuffle_i64x2::<0x44>(t5, t7);
        let u7 = _mm512_shuffle_i64x2::<0xEE>(t5, t7);

        [
            _mm512_shuffle_i64x2::<0x88>(u0, u4),
            _mm512_shuffle_i64x2::<0x88>(u1, u5),
            _mm512_shuffle_i64x2::<0xDD>(u0, u4),
            _mm512_shuffle_i64x2::<0xDD>(u1, u5),
            _mm512_shuffle_i64x2::<0x88>(u2, u6),
            _mm512_shuffle_i64x2::<0x88>(u3, u7),
            _mm512_shuffle_i64x2::<0xDD>(u2, u6),
            _mm512_shuffle_i64x2::<0xDD>(u3, u7),
        ]
    }

    /// Squeezes the first 4 state words (32 bytes per lane) into 8 `B256` digests.
    #[target_feature(enable = "avx512f")]
    #[inline]
    fn squeeze_x8(state: &[__m512i; 25], out: &mut [B256; 8]) {
        let t0 = _mm512_unpacklo_epi64(state[0], state[1]);
        let t1 = _mm512_unpackhi_epi64(state[0], state[1]);
        let t2 = _mm512_unpacklo_epi64(state[2], state[3]);
        let t3 = _mm512_unpackhi_epi64(state[2], state[3]);

        let u0 = _mm512_shuffle_i64x2::<0x44>(t0, t2);
        let u2 = _mm512_shuffle_i64x2::<0xEE>(t0, t2);
        let u1 = _mm512_shuffle_i64x2::<0x44>(t1, t3);
        let u3 = _mm512_shuffle_i64x2::<0xEE>(t1, t3);

        let h01 = _mm512_shuffle_i64x2::<0x88>(u0, u1);
        let h23 = _mm512_shuffle_i64x2::<0xDD>(u0, u1);
        let h45 = _mm512_shuffle_i64x2::<0x88>(u2, u3);
        let h67 = _mm512_shuffle_i64x2::<0xDD>(u2, u3);

        let dst = out.as_mut_ptr().cast::<__m512i>();
        // SAFETY: `out` is `[B256; 8]` (256 bytes = 4 x 64 bytes), so writing 4 unaligned
        // 512-bit vectors at offsets 0..4 stays strictly within `out`.
        unsafe {
            _mm512_storeu_si512(dst, h01);
            _mm512_storeu_si512(dst.add(1), h23);
            _mm512_storeu_si512(dst.add(2), h45);
            _mm512_storeu_si512(dst.add(3), h67);
        }
    }

    /// Absorbs one 17-word block from 8 pointers into `state[0..17]` by XOR.
    ///
    /// # Safety
    /// Every pointer in `ptrs` must be valid for reading 17 consecutive `u64` values.
    #[target_feature(enable = "avx512f")]
    #[inline]
    unsafe fn absorb_block_x8(
        state: &mut [__m512i; 25],
        ptrs: &[*const u64; 8],
        first_block: bool,
    ) {
        // SAFETY: Precondition guarantees each pointer has at least 17 valid `u64`s.
        let (lo_rows, hi_rows, w16) = unsafe {
            let lo = [
                _mm512_loadu_si512(ptrs[0].cast()),
                _mm512_loadu_si512(ptrs[1].cast()),
                _mm512_loadu_si512(ptrs[2].cast()),
                _mm512_loadu_si512(ptrs[3].cast()),
                _mm512_loadu_si512(ptrs[4].cast()),
                _mm512_loadu_si512(ptrs[5].cast()),
                _mm512_loadu_si512(ptrs[6].cast()),
                _mm512_loadu_si512(ptrs[7].cast()),
            ];
            let hi = [
                _mm512_loadu_si512(ptrs[0].add(8).cast()),
                _mm512_loadu_si512(ptrs[1].add(8).cast()),
                _mm512_loadu_si512(ptrs[2].add(8).cast()),
                _mm512_loadu_si512(ptrs[3].add(8).cast()),
                _mm512_loadu_si512(ptrs[4].add(8).cast()),
                _mm512_loadu_si512(ptrs[5].add(8).cast()),
                _mm512_loadu_si512(ptrs[6].add(8).cast()),
                _mm512_loadu_si512(ptrs[7].add(8).cast()),
            ];
            let w16 = _mm512_set_epi64(
                *ptrs[7].add(16) as i64,
                *ptrs[6].add(16) as i64,
                *ptrs[5].add(16) as i64,
                *ptrs[4].add(16) as i64,
                *ptrs[3].add(16) as i64,
                *ptrs[2].add(16) as i64,
                *ptrs[1].add(16) as i64,
                *ptrs[0].add(16) as i64,
            );
            (lo, hi, w16)
        };

        let lo_cols = transpose_8x8(lo_rows);
        let hi_cols = transpose_8x8(hi_rows);

        if first_block {
            state[..8].copy_from_slice(&lo_cols);
            state[8..16].copy_from_slice(&hi_cols);
            state[16] = w16;
        } else {
            for i in 0..8 {
                state[i] = _mm512_xor_si512(state[i], lo_cols[i]);
                state[8 + i] = _mm512_xor_si512(state[8 + i], hi_cols[i]);
            }
            state[16] = _mm512_xor_si512(state[16], w16);
        }
    }

    /// Fast path for 8 one-block messages each shorter than 64 bytes: words 8..16 are all zero
    /// and word 16 is `0x8000_0000_0000_0000`, saving one full 8x8 transpose.
    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn keccak_1block_short_x8(
        blocks: *const [u64; RATE_WORDS],
        out: &mut [B256; 8],
    ) {
        let zero = _mm512_setzero_si512();
        let mut state = [zero; 25];
        // SAFETY: Caller guarantees 8 initialized slots of 17 u64s (>= 8).
        let lo_rows = unsafe {
            [
                _mm512_loadu_si512(blocks.add(0).cast()),
                _mm512_loadu_si512(blocks.add(1).cast()),
                _mm512_loadu_si512(blocks.add(2).cast()),
                _mm512_loadu_si512(blocks.add(3).cast()),
                _mm512_loadu_si512(blocks.add(4).cast()),
                _mm512_loadu_si512(blocks.add(5).cast()),
                _mm512_loadu_si512(blocks.add(6).cast()),
                _mm512_loadu_si512(blocks.add(7).cast()),
            ]
        };
        let lo_cols = transpose_8x8(lo_rows);
        state[..8].copy_from_slice(&lo_cols);
        state[16] = _mm512_set1_epi64(i64::MIN);
        keccak_f1600_x8(&mut state);
        squeeze_x8(&state, out);
    }

    /// Hashes 8 padded messages of identical block count `BLOCKS`.
    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn keccak_uniform_x8<const BLOCKS: usize, const WORDS: usize>(
        blocks: *const [u64; WORDS],
        out: &mut [B256; 8],
    ) {
        debug_assert_eq!(WORDS, BLOCKS * RATE_WORDS);
        let zero = _mm512_setzero_si512();
        let mut state = [zero; 25];
        for blk in 0..BLOCKS {
            let off = blk * RATE_WORDS;
            // SAFETY: Caller guarantees 8 initialized [u64; WORDS] slots and WORDS == BLOCKS *
            // RATE_WORDS.
            unsafe {
                let ptrs = [
                    blocks.add(0).cast::<u64>().add(off),
                    blocks.add(1).cast::<u64>().add(off),
                    blocks.add(2).cast::<u64>().add(off),
                    blocks.add(3).cast::<u64>().add(off),
                    blocks.add(4).cast::<u64>().add(off),
                    blocks.add(5).cast::<u64>().add(off),
                    blocks.add(6).cast::<u64>().add(off),
                    blocks.add(7).cast::<u64>().add(off),
                ];
                absorb_block_x8(&mut state, &ptrs, blk == 0);
            }
            keccak_f1600_x8(&mut state);
        }
        squeeze_x8(&state, out);
    }
}

#[cfg(all(feature = "std", target_arch = "x86_64"))]
mod avx2 {
    use super::{
        mb::{keccak_round_rmd, perm4_avx2_body},
        RATE_WORDS, RC,
    };
    use alloy_primitives::B256;
    use core::arch::x86_64::*;

    /// 4-way Keccak-f[1600] permutation using AVX2.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn keccak_f1600_x4(a: &mut [__m256i; 25]) {
        perm4_avx2_body!(a);
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn transpose_4x4(r: [__m256i; 4]) -> [__m256i; 4] {
        let t0 = _mm256_unpacklo_epi64(r[0], r[1]);
        let t1 = _mm256_unpackhi_epi64(r[0], r[1]);
        let t2 = _mm256_unpacklo_epi64(r[2], r[3]);
        let t3 = _mm256_unpackhi_epi64(r[2], r[3]);
        [
            _mm256_permute2x128_si256::<0x20>(t0, t2),
            _mm256_permute2x128_si256::<0x20>(t1, t3),
            _mm256_permute2x128_si256::<0x31>(t0, t2),
            _mm256_permute2x128_si256::<0x31>(t1, t3),
        ]
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn squeeze_x4(state: &[__m256i; 25], out: &mut [B256; 8]) {
        let rows = transpose_4x4([state[0], state[1], state[2], state[3]]);
        let dst = out.as_mut_ptr().cast::<__m256i>();
        // SAFETY: `out` is `[B256; 8]` (256 bytes >= 4 x 32 bytes).
        unsafe {
            _mm256_storeu_si256(dst, rows[0]);
            _mm256_storeu_si256(dst.add(1), rows[1]);
            _mm256_storeu_si256(dst.add(2), rows[2]);
            _mm256_storeu_si256(dst.add(3), rows[3]);
        }
    }

    /// # Safety
    /// Every pointer in `ptrs` must be valid for reading 17 consecutive `u64` values.
    #[target_feature(enable = "avx2")]
    #[inline]
    unsafe fn absorb_block_x4(
        state: &mut [__m256i; 25],
        ptrs: &[*const u64; 4],
        first_block: bool,
    ) {
        for group in 0..4 {
            let off = group * 4;
            // SAFETY: Precondition guarantees each pointer has at least 17 valid `u64`s.
            let rows = unsafe {
                [
                    _mm256_loadu_si256(ptrs[0].add(off).cast()),
                    _mm256_loadu_si256(ptrs[1].add(off).cast()),
                    _mm256_loadu_si256(ptrs[2].add(off).cast()),
                    _mm256_loadu_si256(ptrs[3].add(off).cast()),
                ]
            };
            let cols = transpose_4x4(rows);
            if first_block {
                state[off..off + 4].copy_from_slice(&cols);
            } else {
                for i in 0..4 {
                    state[off + i] = _mm256_xor_si256(state[off + i], cols[i]);
                }
            }
        }
        // SAFETY: Word 16 is within the 17-word block.
        let w16 = unsafe {
            _mm256_set_epi64x(
                *ptrs[3].add(16) as i64,
                *ptrs[2].add(16) as i64,
                *ptrs[1].add(16) as i64,
                *ptrs[0].add(16) as i64,
            )
        };
        state[16] = if first_block { w16 } else { _mm256_xor_si256(state[16], w16) };
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn keccak_uniform_x4<const BLOCKS: usize, const WORDS: usize>(
        blocks: *const [u64; WORDS],
        out: &mut [B256; 8],
    ) {
        debug_assert_eq!(WORDS, BLOCKS * RATE_WORDS);
        let zero = _mm256_setzero_si256();
        let mut state = [zero; 25];
        for blk in 0..BLOCKS {
            let off = blk * RATE_WORDS;
            // SAFETY: Caller guarantees 4 initialized [u64; WORDS] slots and WORDS == BLOCKS *
            // RATE_WORDS.
            unsafe {
                let ptrs = [
                    blocks.add(0).cast::<u64>().add(off),
                    blocks.add(1).cast::<u64>().add(off),
                    blocks.add(2).cast::<u64>().add(off),
                    blocks.add(3).cast::<u64>().add(off),
                ];
                absorb_block_x4(&mut state, &ptrs, blk == 0);
            }
            keccak_f1600_x4(&mut state);
        }
        squeeze_x4(&state, out);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{rc::Rc, vec};

    fn test_payload(seed: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((seed.wrapping_mul(131) ^ i.wrapping_mul(37) ^ (i >> 3)) & 0xff) as u8)
            .collect()
    }

    /// Every length in `0..=600` plus the lengths around each block boundary up to 6 blocks.
    fn test_lengths() -> Vec<usize> {
        let mut lengths: Vec<usize> = (0..=600).collect();
        for blocks in 1..=6 {
            let boundary = blocks * KECCAK256_RATE;
            lengths.extend([boundary - 2, boundary - 1, boundary, boundary + 1]);
        }
        lengths.sort_unstable();
        lengths.dedup();
        lengths
    }

    fn supported_backends() -> Vec<KeccakBackend> {
        let backends: Vec<_> =
            KeccakBackend::ALL.into_iter().filter(|backend| backend.is_supported()).collect();
        assert!(backends.contains(&KeccakBackend::Scalar));
        backends
    }

    fn batcher_hashes(backend: KeccakBackend, inputs: &[Vec<u8>]) -> Vec<B256> {
        let mut batcher = KeccakBatcher::<usize>::with_backend(backend);
        let mut results = vec![None; inputs.len()];
        let mut on_hash = |idx: usize, hash: B256| {
            assert!(results[idx].is_none(), "hash reported twice");
            results[idx] = Some(hash);
        };
        for (i, msg) in inputs.iter().enumerate() {
            batcher.push(msg, i, &mut on_hash);
        }
        batcher.flush(&mut on_hash);
        results.into_iter().map(|hash| hash.expect("hash not reported")).collect()
    }

    #[test]
    fn backends_match_keccak256_on_every_length() {
        let lengths = test_lengths();
        for backend in supported_backends() {
            for &len in &lengths {
                // 11 inputs: one full batch (or two for AVX2) plus a mixed tail in `flush`.
                let inputs: Vec<_> = (0..11).map(|i| test_payload(i + len * 17, len)).collect();
                let expected: Vec<_> = inputs.iter().map(keccak256).collect();
                assert_eq!(batcher_hashes(backend, &inputs), expected, "{backend:?} len={len}");

                let mut out = vec![B256::ZERO; inputs.len()];
                backend.keccak256_batch_into(&inputs, &mut out);
                assert_eq!(out, expected, "{backend:?} batch_into len={len}");
            }
        }
    }

    #[test]
    fn backends_match_keccak256_on_mixed_lengths() {
        let lengths = test_lengths();
        for backend in supported_backends() {
            for count in 0..=40 {
                let inputs: Vec<_> = (0..count)
                    .map(|i| {
                        let len = lengths[(i * 97 + count * 31) % lengths.len()];
                        test_payload(i * 29 + count, len)
                    })
                    .collect();
                let expected: Vec<_> = inputs.iter().map(keccak256).collect();
                assert_eq!(batcher_hashes(backend, &inputs), expected, "{backend:?} n={count}");

                let mut out = vec![B256::ZERO; count];
                backend.keccak256_batch_into(&inputs, &mut out);
                assert_eq!(out, expected, "{backend:?} batch_into n={count}");

                let mut streamed = Vec::new();
                backend.keccak256_batch_with(
                    inputs.iter().enumerate(),
                    |(_, input)| input.as_slice(),
                    |(i, _), hash| streamed.push((i, hash)),
                );
                assert_eq!(
                    streamed,
                    expected.iter().copied().enumerate().collect::<Vec<_>>(),
                    "{backend:?} batch_with n={count}"
                );
            }
        }
        assert_eq!(
            keccak256_batch(&[b"a".as_slice(), b"bc", &[0u8; 300]]),
            vec![keccak256(b"a"), keccak256(b"bc"), keccak256([0u8; 300])]
        );
    }

    #[test]
    fn batch_with_hashes_state_keys_in_order() {
        for backend in supported_backends() {
            for count in 0..=33usize {
                let addresses: Vec<[u8; 20]> = (0..count).map(|i| [i as u8 ^ 0x5a; 20]).collect();
                let slots: Vec<B256> = (0..count).map(|i| B256::with_last_byte(i as u8)).collect();

                let mut hashed = Vec::new();
                backend.keccak256_batch_with(&addresses, |a| **a, |a, h| hashed.push((*a, h)));
                let expected: Vec<_> = addresses.iter().map(|a| (*a, keccak256(a))).collect();
                assert_eq!(hashed, expected, "{backend:?} addresses n={count}");

                let mut hashed = Vec::new();
                backend.keccak256_batch_with(slots.clone(), |s| *s, |s, h| hashed.push((s, h)));
                let expected: Vec<_> = slots.iter().map(|s| (*s, keccak256(s))).collect();
                assert_eq!(hashed, expected, "{backend:?} slots n={count}");
            }
        }
    }

    #[test]
    fn batch_with_moves_every_item_exactly_once() {
        for backend in supported_backends() {
            let tracker = Rc::new(());
            let items: Vec<_> = (0..19).map(|i| (Rc::clone(&tracker), [i as u8; 32])).collect();
            let mut seen = Vec::new();
            backend.keccak256_batch_with(
                items,
                |(_, key)| *key,
                |(rc, key), hash| {
                    assert_eq!(hash, keccak256(key));
                    seen.push(key[0]);
                    drop(rc);
                },
            );
            assert_eq!(seen, (0..19).collect::<Vec<u8>>());
            assert_eq!(Rc::strong_count(&tracker), 1, "{backend:?}");

            // Items still buffered when the callback panics are dropped exactly once.
            let tracker = Rc::new(());
            let items: Vec<_> = (0..12).map(|i| (Rc::clone(&tracker), [i as u8; 20])).collect();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                backend.keccak256_batch_with(
                    items,
                    |(_, key)| *key,
                    |(_, key), _| assert_ne!(key[0], 2, "stop"),
                );
            }));
            assert!(result.is_err());
            assert_eq!(Rc::strong_count(&tracker), 1, "{backend:?}");
        }
    }

    #[test]
    fn push_with_matches_keccak256() {
        for backend in supported_backends() {
            for count in 1..=20usize {
                let mut batcher = KeccakBatcher::<usize>::with_backend(backend);
                let inputs: Vec<_> =
                    (0..count).map(|i| test_payload(i, (i * 37 + count) % 136)).collect();
                let mut results = vec![None; count];
                let mut on_hash = |idx: usize, hash: B256| {
                    assert!(results[idx].is_none());
                    results[idx] = Some(hash);
                };
                for (i, input) in inputs.iter().enumerate() {
                    if i % 5 == 4 {
                        // Skipped encodings are not hashed and do not disturb the batch.
                        batcher.push_with(
                            usize::MAX,
                            |buf| {
                                buf[..3].copy_from_slice(&[1, 2, 3]);
                                buf[..3].fill(0);
                                None
                            },
                            &mut on_hash,
                        );
                    }
                    if i % 3 == 0 {
                        batcher.push(input, i, &mut on_hash);
                    } else {
                        batcher.push_with(
                            i,
                            |buf| {
                                buf[..input.len()].copy_from_slice(input);
                                Some(input.len())
                            },
                            &mut on_hash,
                        );
                    }
                }
                batcher.flush(&mut on_hash);
                for (i, input) in inputs.iter().enumerate() {
                    assert_eq!(results[i], Some(keccak256(input)), "{backend:?} n={count} i={i}");
                }
            }
        }
    }

    #[test]
    fn detect_and_override() {
        let detected = KeccakBackend::detect();
        assert!(detected.is_supported());
        for backend in supported_backends() {
            KeccakBackend::set_override(Some(backend));
            assert_eq!(KeccakBackend::detect(), backend);
            assert_eq!(KeccakBatcher::<u8>::new().backend(), backend);
        }
        KeccakBackend::set_override(None);
        assert_eq!(KeccakBackend::detect(), detected);
    }
}
