//! Batched SIMD Keccak-256 hashing and direct RLP encoders for the arena sparse trie.
//!
//! Computes up to 8 independent Keccak-256 hashes per permutation using AVX-512F (or 4 per
//! permutation using AVX2), falling back to scalar `alloy_primitives::keccak256` on other targets
//! or single-item flushes.

use alloc::vec::Vec;
use alloy_primitives::{keccak256, B256};
use alloy_trie::nodes::{ExtensionNode, LeafNode};
use core::mem::MaybeUninit;
use reth_trie_common::Nibbles;

/// RLP code for an empty byte string (`0x80`).
const EMPTY_STRING_CODE: u8 = 0x80;
/// Keccak-256 rate in bytes (1088 bits).
const RATE_BYTES: usize = 136;
/// Keccak-256 rate in 64-bit words.
const RATE_WORDS: usize = RATE_BYTES / 8;
/// Maximum SIMD batch width (AVX-512F processes 8 64-bit lanes simultaneously).
const MAX_WIDTH: usize = 8;

/// Keccak-f\[1600\] 24 round constants.
#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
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

/// Zero block used for inactive SIMD lanes.
#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
#[repr(C, align(64))]
struct AlignedZeroBlock([u64; RATE_WORDS]);

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
static ZERO_BLOCK: AlignedZeroBlock = AlignedZeroBlock([0u64; RATE_WORDS]);

/// Selected SIMD backend detected at runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SimdBackend {
    /// 8-way AVX-512F Keccak-f\[1600\].
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    Avx512,
    /// 4-way AVX2 Keccak-f\[1600\].
    #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
    Avx2,
    /// Scalar fallback using `alloy_primitives::keccak256`.
    Scalar,
}

impl SimdBackend {
    /// Detects the fastest Keccak SIMD backend supported by the current CPU.
    #[inline]
    pub(super) fn detect() -> Self {
        #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
        {
            if std::arch::is_x86_feature_detected!("avx512f") {
                return Self::Avx512;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                return Self::Avx2;
            }
        }
        Self::Scalar
    }

    /// Returns the number of parallel lanes processed by this backend.
    #[inline]
    const fn width(self) -> usize {
        match self {
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            Self::Avx512 => 8,
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            Self::Avx2 => 4,
            Self::Scalar => 1,
        }
    }
}

/// Fixed-block-count bucket holding up to `MAX_WIDTH` padded Keccak-256 messages.
#[repr(C, align(64))]
struct Bucket<T: Copy, const WORDS: usize> {
    blocks: [MaybeUninit<[u64; WORDS]>; MAX_WIDTH],
    tags: [MaybeUninit<T>; MAX_WIDTH],
    /// Original unpadded byte lengths (used for short-message fast path and scalar fallback).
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
    const fn slot_ptr(&self, idx: usize) -> *const u64 {
        self.blocks[idx].as_ptr().cast::<u64>()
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
        let ptr = self.slot_ptr(idx).cast::<u8>();
        let len = self.raw_lens[idx] as usize;
        // SAFETY: `self.blocks[idx]` contains the unpadded message bytes in `0..len`.
        unsafe { core::slice::from_raw_parts(ptr, len) }
    }
}

/// Batched Keccak-256 hasher that buckets inputs by Keccak block count (1..=4 blocks, up to 543
/// bytes — covering every MPT branch, extension, and typical leaf) and hashes full batches in
/// parallel using SIMD.
pub(super) struct KeccakBatcher<T: Copy> {
    backend: SimdBackend,
    b1: Bucket<T, { RATE_WORDS }>,
    b2: Bucket<T, { RATE_WORDS * 2 }>,
    b3: Bucket<T, { RATE_WORDS * 3 }>,
    b4: Bucket<T, { RATE_WORDS * 4 }>,
}

impl<T: Copy> KeccakBatcher<T> {
    /// Creates a new batcher with runtime-detected SIMD backend.
    #[inline]
    pub(super) fn new() -> Self {
        Self::with_backend(SimdBackend::detect())
    }

    /// Creates a new batcher using an explicit SIMD backend (primarily for testing).
    #[inline]
    pub(super) const fn with_backend(backend: SimdBackend) -> Self {
        Self { backend, b1: Bucket::new(), b2: Bucket::new(), b3: Bucket::new(), b4: Bucket::new() }
    }

    /// Encodes a leaf node directly into the 1-block bucket when `value.len() <= 55` (all
    /// storage slots and typical accounts), avoiding an intermediate stack copy.
    ///
    /// Returns `Some(rlp_node)` when the encoded leaf is shorter than 32 bytes (embedded directly),
    /// or `None` once the leaf has been enqueued (and possibly flushed via `on_hash`).
    #[inline]
    pub(super) fn push_leaf_direct(
        &mut self,
        key: &Nibbles,
        value: &[u8],
        tag: T,
        spill_buf: &mut Vec<u8>,
        on_hash: &mut impl FnMut(T, B256),
    ) -> Option<reth_trie_common::RlpNode> {
        if value.len() <= 55 && !matches!(self.backend, SimdBackend::Scalar) {
            let slot = self.b1.len;
            let dst_ptr = self.b1.slot_mut_bytes(slot);
            // SAFETY: self.b1.blocks[slot] is RATE_BYTES (136) bytes; a leaf with
            // value.len() <= 55 encodes to at most 2 + 1 + 33 + 1 + 55 = 92 < 136 bytes.
            let pos = unsafe {
                core::ptr::write_bytes(dst_ptr, 0, RATE_BYTES);
                let buf = core::slice::from_raw_parts_mut(dst_ptr, RATE_BYTES);
                encode_leaf_short_into(key, value, buf)
            };
            if pos < 32 {
                // SAFETY: 0..pos was just initialized by encode_leaf_short_into.
                let raw = unsafe { core::slice::from_raw_parts(dst_ptr, pos) };
                return Some(reth_trie_common::RlpNode::from_raw(raw).expect("rlp len < 32"));
            }
            // SAFETY: pos < RATE_BYTES.
            unsafe {
                *dst_ptr.add(pos) = 0x01;
                *dst_ptr.add(RATE_BYTES - 1) |= 0x80;
            }
            self.b1.tags[slot].write(tag);
            self.b1.raw_lens[slot] = pos as u16;
            if pos > self.b1.max_raw_len {
                self.b1.max_raw_len = pos;
            }
            self.b1.len = slot + 1;
            if self.b1.len == self.backend.width() {
                self.flush_b1_full(on_hash);
            }
            return None;
        }

        let mut stack_buf = [0u8; 136];
        let rlp = encode_leaf_rlp(key, value, &mut stack_buf, spill_buf);
        if rlp.len() < 32 {
            Some(reth_trie_common::RlpNode::from_raw(rlp).expect("rlp len < 32"))
        } else {
            self.push(rlp, tag, on_hash);
            None
        }
    }

    /// Enqueues `msg` for Keccak-256 hashing. May immediately invoke `on_hash` for completed
    /// batches (or directly for messages exceeding 4 Keccak blocks / scalar backend).
    #[inline]
    pub(super) fn push(&mut self, msg: &[u8], tag: T, on_hash: &mut impl FnMut(T, B256)) {
        if matches!(self.backend, SimdBackend::Scalar) {
            on_hash(tag, keccak256(msg));
            return;
        }

        let width = self.backend.width();
        let len = msg.len();
        if len < RATE_BYTES {
            if self.b1.push_padded(msg, tag) == width {
                self.flush_b1_full(on_hash);
            }
        } else if len < RATE_BYTES * 2 {
            if self.b2.push_padded(msg, tag) == width {
                self.flush_b2_full(on_hash);
            }
        } else if len < RATE_BYTES * 3 {
            if self.b3.push_padded(msg, tag) == width {
                self.flush_b3_full(on_hash);
            }
        } else if len < RATE_BYTES * 4 {
            if self.b4.push_padded(msg, tag) == width {
                self.flush_b4_full(on_hash);
            }
        } else {
            on_hash(tag, keccak256(msg));
        }
    }

    #[inline]
    fn flush_b1_full(&mut self, on_hash: &mut impl FnMut(T, B256)) {
        let short = self.b1.max_raw_len < 64;
        let mut out = [B256::ZERO; MAX_WIDTH];
        let width = self.backend.width();
        match self.backend {
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx512 => {
                // SAFETY: `SimdBackend::Avx512` is only selected when `avx512f` is detected.
                unsafe {
                    if short {
                        avx512::keccak_1block_short_x8(self.b1.blocks.as_ptr().cast(), &mut out);
                    } else {
                        avx512::keccak_uniform_x8::<1, { RATE_WORDS }>(
                            self.b1.blocks.as_ptr().cast(),
                            &mut out,
                        );
                    }
                }
            }
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx2 => {
                // SAFETY: SimdBackend::Avx2 is only selected when avx2 is detected and 4 slots
                // are initialized.
                unsafe {
                    avx2::keccak_uniform_x4::<1, { RATE_WORDS }>(
                        self.b1.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            SimdBackend::Scalar => unreachable!(),
        }
        for (i, hash) in out.into_iter().take(width).enumerate() {
            on_hash(self.b1.tag(i), hash);
        }
        self.b1.clear();
    }

    #[inline]
    fn flush_b2_full(&mut self, on_hash: &mut impl FnMut(T, B256)) {
        let mut out = [B256::ZERO; MAX_WIDTH];
        let width = self.backend.width();
        match self.backend {
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx512 => {
                // SAFETY: `SimdBackend::Avx512` is only selected when `avx512f` is detected.
                unsafe {
                    avx512::keccak_uniform_x8::<2, { RATE_WORDS * 2 }>(
                        self.b2.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx2 => {
                // SAFETY: SimdBackend::Avx2 is only selected when avx2 is detected and 4 slots
                // are initialized.
                unsafe {
                    avx2::keccak_uniform_x4::<2, { RATE_WORDS * 2 }>(
                        self.b2.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            SimdBackend::Scalar => unreachable!(),
        }
        for (i, hash) in out.into_iter().take(width).enumerate() {
            on_hash(self.b2.tag(i), hash);
        }
        self.b2.clear();
    }

    #[inline]
    fn flush_b3_full(&mut self, on_hash: &mut impl FnMut(T, B256)) {
        let mut out = [B256::ZERO; MAX_WIDTH];
        let width = self.backend.width();
        match self.backend {
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx512 => {
                // SAFETY: `SimdBackend::Avx512` is only selected when `avx512f` is detected.
                unsafe {
                    avx512::keccak_uniform_x8::<3, { RATE_WORDS * 3 }>(
                        self.b3.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx2 => {
                // SAFETY: SimdBackend::Avx2 is only selected when avx2 is detected and 4 slots
                // are initialized.
                unsafe {
                    avx2::keccak_uniform_x4::<3, { RATE_WORDS * 3 }>(
                        self.b3.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            SimdBackend::Scalar => unreachable!(),
        }
        for (i, hash) in out.into_iter().take(width).enumerate() {
            on_hash(self.b3.tag(i), hash);
        }
        self.b3.clear();
    }

    #[inline]
    fn flush_b4_full(&mut self, on_hash: &mut impl FnMut(T, B256)) {
        let mut out = [B256::ZERO; MAX_WIDTH];
        let width = self.backend.width();
        match self.backend {
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx512 => {
                // SAFETY: `SimdBackend::Avx512` is only selected when `avx512f` is detected.
                unsafe {
                    avx512::keccak_uniform_x8::<4, { RATE_WORDS * 4 }>(
                        self.b4.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
            SimdBackend::Avx2 => {
                // SAFETY: SimdBackend::Avx2 is only selected when avx2 is detected and 4 slots
                // are initialized.
                unsafe {
                    avx2::keccak_uniform_x4::<4, { RATE_WORDS * 4 }>(
                        self.b4.blocks.as_ptr().cast(),
                        &mut out,
                    );
                }
            }
            SimdBackend::Scalar => unreachable!(),
        }
        for (i, hash) in out.into_iter().take(width).enumerate() {
            on_hash(self.b4.tag(i), hash);
        }
        self.b4.clear();
    }

    /// Flushes all remaining queued messages across all buckets, packing them longest-first into
    /// SIMD batches to minimize total Keccak-f\[1600\] permutations.
    pub(super) fn flush(&mut self, on_hash: &mut impl FnMut(T, B256)) {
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

        #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
        {
            const MAX_PENDING: usize = (MAX_WIDTH - 1) * 4;
            let mut ptrs = [ZERO_BLOCK.0.as_ptr(); MAX_PENDING];
            let mut block_counts = [0u8; MAX_PENDING];
            let mut raw_lens = [0u16; MAX_PENDING];
            let mut tags = [MaybeUninit::<T>::uninit(); MAX_PENDING];
            let mut n = 0usize;

            for i in 0..self.b4.len {
                ptrs[n] = self.b4.slot_ptr(i);
                block_counts[n] = 4;
                raw_lens[n] = self.b4.raw_lens[i];
                tags[n].write(self.b4.tag(i));
                n += 1;
            }
            for i in 0..self.b3.len {
                ptrs[n] = self.b3.slot_ptr(i);
                block_counts[n] = 3;
                raw_lens[n] = self.b3.raw_lens[i];
                tags[n].write(self.b3.tag(i));
                n += 1;
            }
            for i in 0..self.b2.len {
                ptrs[n] = self.b2.slot_ptr(i);
                block_counts[n] = 2;
                raw_lens[n] = self.b2.raw_lens[i];
                tags[n].write(self.b2.tag(i));
                n += 1;
            }
            for i in 0..self.b1.len {
                ptrs[n] = self.b1.slot_ptr(i);
                block_counts[n] = 1;
                raw_lens[n] = self.b1.raw_lens[i];
                tags[n].write(self.b1.tag(i));
                n += 1;
            }

            let width = self.backend.width();
            let mut offset = 0usize;
            while offset < n {
                let count = (n - offset).min(width);
                if count == 1 {
                    // SAFETY: `ptrs[offset]` points to the bucket slot whose first
                    // `raw_lens[offset]` bytes hold the unpadded message, and `tags[offset]`
                    // was initialized above.
                    let (raw, tag) = unsafe {
                        (
                            core::slice::from_raw_parts(
                                ptrs[offset].cast::<u8>(),
                                raw_lens[offset] as usize,
                            ),
                            tags[offset].assume_init(),
                        )
                    };
                    on_hash(tag, keccak256(raw));
                    offset += 1;
                    continue;
                }

                let mut batch_ptrs = [ZERO_BLOCK.0.as_ptr(); MAX_WIDTH];
                let mut batch_blocks = [0u8; MAX_WIDTH];
                batch_ptrs[..count].copy_from_slice(&ptrs[offset..offset + count]);
                batch_blocks[..count].copy_from_slice(&block_counts[offset..offset + count]);

                let mut out = [B256::ZERO; MAX_WIDTH];
                match self.backend {
                    SimdBackend::Avx512 => {
                        // SAFETY: `SimdBackend::Avx512` is only selected when `avx512f` is
                        // detected. Every `batch_ptrs[i]` points to at least
                        // `batch_blocks[i] * RATE_WORDS` valid `u64`s (or `ZERO_BLOCK`).
                        unsafe {
                            avx512::keccak_mixed_x8(&batch_ptrs, &batch_blocks, count, &mut out);
                        }
                    }
                    SimdBackend::Avx2 => {
                        // SAFETY: `SimdBackend::Avx2` is only selected when `avx2` is detected.
                        // Every `batch_ptrs[i]` points to at least
                        // `batch_blocks[i] * RATE_WORDS` valid `u64`s (or `ZERO_BLOCK`).
                        unsafe {
                            avx2::keccak_mixed_x4(&batch_ptrs, &batch_blocks, count, &mut out);
                        }
                    }
                    SimdBackend::Scalar => unreachable!(),
                }

                for (i, hash) in out.into_iter().take(count).enumerate() {
                    // SAFETY: `tags[offset + i]` was initialized above.
                    let tag = unsafe { tags[offset + i].assume_init() };
                    on_hash(tag, hash);
                }
                offset += count;
            }
        }

        self.b1.clear();
        self.b2.clear();
        self.b3.clear();
        self.b4.clear();
    }
}

/// Returns the number of bytes required to encode an RLP length prefix for `payload_len`.
#[inline]
const fn rlp_length_of_length(payload_len: usize) -> usize {
    if payload_len <= 55 {
        1
    } else {
        1 + (usize::BITS as usize / 8 - (payload_len.leading_zeros() as usize / 8))
    }
}

/// Appends an RLP string (`list = false`) or list (`list = true`) header to `out`.
#[inline]
fn push_rlp_header(out: &mut Vec<u8>, list: bool, payload_len: usize) {
    let base: u8 = if list { 0xc0 } else { EMPTY_STRING_CODE };
    if payload_len <= 55 {
        out.push(base + payload_len as u8);
    } else {
        let be = payload_len.to_be_bytes();
        let leading = (payload_len.leading_zeros() as usize) / 8;
        let len_bytes = &be[leading..];
        out.push(base + 55 + len_bytes.len() as u8);
        out.extend_from_slice(len_bytes);
    }
}

/// Writes the compact hex-prefix encoding of `nibbles` directly into `dst`, returning the number
/// of bytes written (`nibbles.len() / 2 + 1`).
///
/// Mirrors `alloy_trie::nodes::encode_path_leaf` without constructing an intermediate `SmallVec`.
#[inline]
fn encode_compact_path(nibbles: &Nibbles, is_leaf: bool, dst: &mut [u8]) -> usize {
    let mut n = *nibbles;
    let len = n.len();
    let out_len = len / 2 + 1;
    let (even_flag, odd_flag) = if is_leaf {
        (LeafNode::EVEN_FLAG, LeafNode::ODD_FLAG)
    } else {
        (ExtensionNode::EVEN_FLAG, ExtensionNode::ODD_FLAG)
    };
    let limbs = *n.as_mut_uint_unchecked().as_limbs();
    let mut tmp = [0u8; 36];
    if len & 1 != 0 {
        let shifted = [
            limbs[3] >> 4,
            (limbs[2] >> 4) | (limbs[3] << 60),
            (limbs[1] >> 4) | (limbs[2] << 60),
            (limbs[0] >> 4) | (limbs[1] << 60),
        ];
        tmp[0..8].copy_from_slice(&shifted[0].to_be_bytes());
        tmp[8..16].copy_from_slice(&shifted[1].to_be_bytes());
        tmp[16..24].copy_from_slice(&shifted[2].to_be_bytes());
        tmp[24..32].copy_from_slice(&shifted[3].to_be_bytes());
        tmp[0] |= odd_flag;
    } else {
        tmp[0] = even_flag;
        tmp[1..9].copy_from_slice(&limbs[3].to_be_bytes());
        tmp[9..17].copy_from_slice(&limbs[2].to_be_bytes());
        tmp[17..25].copy_from_slice(&limbs[1].to_be_bytes());
        tmp[25..33].copy_from_slice(&limbs[0].to_be_bytes());
    }
    dst[..out_len].copy_from_slice(&tmp[..out_len]);
    out_len
}

/// Encodes a leaf node with `value.len() <= 55` directly into `dst` (`dst.len() >= 92`),
/// returning the number of bytes written.
#[inline]
fn encode_leaf_short_into(key: &Nibbles, value: &[u8], dst: &mut [u8]) -> usize {
    let key_bytes_len = key.len() / 2 + 1;
    let rlp_key_len = if key_bytes_len == 1 { 1 } else { 1 + key_bytes_len };
    let val_len = value.len();
    debug_assert!(val_len <= 55);
    let rlp_val_len = if val_len == 1 && value[0] < EMPTY_STRING_CODE { 1 } else { 1 + val_len };
    let payload_len = rlp_key_len + rlp_val_len;
    let mut pos = if payload_len <= 55 {
        dst[0] = 0xc0 + payload_len as u8;
        1
    } else {
        dst[0] = 0xf8;
        dst[1] = payload_len as u8;
        2
    };

    if key_bytes_len > 1 {
        dst[pos] = EMPTY_STRING_CODE + key_bytes_len as u8;
        pos += 1;
    }
    pos += encode_compact_path(key, true, &mut dst[pos..]);

    if val_len == 1 && value[0] < EMPTY_STRING_CODE {
        dst[pos] = value[0];
        pos += 1;
    } else {
        dst[pos] = EMPTY_STRING_CODE + val_len as u8;
        pos += 1;
        dst[pos..pos + val_len].copy_from_slice(value);
        pos += val_len;
    }
    pos
}

/// RLP-encodes a leaf node directly into `stack_buf` when it fits (<= 136 bytes, true for all
/// storage slots and standard accounts), spilling to `spill_buf` only for oversized values.
#[inline]
pub(super) fn encode_leaf_rlp<'a>(
    key: &Nibbles,
    value: &[u8],
    stack_buf: &'a mut [u8; 136],
    spill_buf: &'a mut Vec<u8>,
) -> &'a [u8] {
    let key_bytes_len = key.len() / 2 + 1;
    let rlp_key_len = if key_bytes_len == 1 { 1 } else { 1 + key_bytes_len };
    let val_len = value.len();

    // Fast path: value <= 55 bytes (covers all storage slots and typical accounts).
    if val_len <= 55 {
        let pos = encode_leaf_short_into(key, value, stack_buf);
        return &stack_buf[..pos];
    }

    // General path for large leaf values (> 55 bytes).
    spill_buf.clear();
    let rlp_val_len = val_len + rlp_length_of_length(val_len);
    let payload_len = rlp_key_len + rlp_val_len;
    push_rlp_header(spill_buf, true, payload_len);
    let mut path_buf = [0u8; 33];
    let n = encode_compact_path(key, true, &mut path_buf);
    if n > 1 {
        spill_buf.push(EMPTY_STRING_CODE + n as u8);
    }
    spill_buf.extend_from_slice(&path_buf[..n]);
    push_rlp_header(spill_buf, false, val_len);
    spill_buf.extend_from_slice(value);
    spill_buf.as_slice()
}

/// RLP-encodes an extension node directly into `stack_buf`.
///
/// The maximum encoded extension size is 2 (list header) + 1 (key header) + 33 (key) + 33 (child)
/// = 69 bytes, so it always fits in the 80-byte stack buffer.
#[inline]
pub(super) fn encode_extension_rlp<'a>(
    key: &Nibbles,
    child_rlp: &[u8],
    stack_buf: &'a mut [u8; 80],
) -> &'a [u8] {
    let key_bytes_len = key.len() / 2 + 1;
    let rlp_key_len = if key_bytes_len == 1 { 1 } else { 1 + key_bytes_len };
    let payload_len = rlp_key_len + child_rlp.len();
    let mut pos = if payload_len <= 55 {
        stack_buf[0] = 0xc0 + payload_len as u8;
        1
    } else {
        stack_buf[0] = 0xf8;
        stack_buf[1] = payload_len as u8;
        2
    };

    if key_bytes_len > 1 {
        stack_buf[pos] = EMPTY_STRING_CODE + key_bytes_len as u8;
        pos += 1;
    }
    pos += encode_compact_path(key, false, &mut stack_buf[pos..]);
    stack_buf[pos..pos + child_rlp.len()].copy_from_slice(child_rlp);
    pos += child_rlp.len();
    &stack_buf[..pos]
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
mod avx512 {
    use super::{RATE_WORDS, RC, ZERO_BLOCK};
    use alloy_primitives::B256;
    use core::arch::x86_64::*;

    /// 8-way Keccak-f\[1600\] permutation using AVX-512F `vprolq` and `vpternlogq`.
    #[target_feature(enable = "avx512f")]
    #[inline]
    fn keccak_f1600_x8(a: &mut [__m512i; 25]) {
        for &rc in &RC {
            // Theta: column parities using 2x vpternlogq (0x96 = a ^ b ^ c).
            let c0 = _mm512_ternarylogic_epi64::<0x96>(
                _mm512_ternarylogic_epi64::<0x96>(a[0], a[5], a[10]),
                a[15],
                a[20],
            );
            let c1 = _mm512_ternarylogic_epi64::<0x96>(
                _mm512_ternarylogic_epi64::<0x96>(a[1], a[6], a[11]),
                a[16],
                a[21],
            );
            let c2 = _mm512_ternarylogic_epi64::<0x96>(
                _mm512_ternarylogic_epi64::<0x96>(a[2], a[7], a[12]),
                a[17],
                a[22],
            );
            let c3 = _mm512_ternarylogic_epi64::<0x96>(
                _mm512_ternarylogic_epi64::<0x96>(a[3], a[8], a[13]),
                a[18],
                a[23],
            );
            let c4 = _mm512_ternarylogic_epi64::<0x96>(
                _mm512_ternarylogic_epi64::<0x96>(a[4], a[9], a[14]),
                a[19],
                a[24],
            );

            let d0 = _mm512_xor_si512(c4, _mm512_rol_epi64::<1>(c1));
            let d1 = _mm512_xor_si512(c0, _mm512_rol_epi64::<1>(c2));
            let d2 = _mm512_xor_si512(c1, _mm512_rol_epi64::<1>(c3));
            let d3 = _mm512_xor_si512(c2, _mm512_rol_epi64::<1>(c4));
            let d4 = _mm512_xor_si512(c3, _mm512_rol_epi64::<1>(c0));

            a[0] = _mm512_xor_si512(a[0], d0);
            a[5] = _mm512_xor_si512(a[5], d0);
            a[10] = _mm512_xor_si512(a[10], d0);
            a[15] = _mm512_xor_si512(a[15], d0);
            a[20] = _mm512_xor_si512(a[20], d0);

            a[1] = _mm512_xor_si512(a[1], d1);
            a[6] = _mm512_xor_si512(a[6], d1);
            a[11] = _mm512_xor_si512(a[11], d1);
            a[16] = _mm512_xor_si512(a[16], d1);
            a[21] = _mm512_xor_si512(a[21], d1);

            a[2] = _mm512_xor_si512(a[2], d2);
            a[7] = _mm512_xor_si512(a[7], d2);
            a[12] = _mm512_xor_si512(a[12], d2);
            a[17] = _mm512_xor_si512(a[17], d2);
            a[22] = _mm512_xor_si512(a[22], d2);

            a[3] = _mm512_xor_si512(a[3], d3);
            a[8] = _mm512_xor_si512(a[8], d3);
            a[13] = _mm512_xor_si512(a[13], d3);
            a[18] = _mm512_xor_si512(a[18], d3);
            a[23] = _mm512_xor_si512(a[23], d3);

            a[4] = _mm512_xor_si512(a[4], d4);
            a[9] = _mm512_xor_si512(a[9], d4);
            a[14] = _mm512_xor_si512(a[14], d4);
            a[19] = _mm512_xor_si512(a[19], d4);
            a[24] = _mm512_xor_si512(a[24], d4);

            // Rho + Pi in-place cycle with compile-time rotation immediates.
            let mut last = a[1];
            let t = a[10];
            a[10] = _mm512_rol_epi64::<1>(last);
            last = t;
            let t = a[7];
            a[7] = _mm512_rol_epi64::<3>(last);
            last = t;
            let t = a[11];
            a[11] = _mm512_rol_epi64::<6>(last);
            last = t;
            let t = a[17];
            a[17] = _mm512_rol_epi64::<10>(last);
            last = t;
            let t = a[18];
            a[18] = _mm512_rol_epi64::<15>(last);
            last = t;
            let t = a[3];
            a[3] = _mm512_rol_epi64::<21>(last);
            last = t;
            let t = a[5];
            a[5] = _mm512_rol_epi64::<28>(last);
            last = t;
            let t = a[16];
            a[16] = _mm512_rol_epi64::<36>(last);
            last = t;
            let t = a[8];
            a[8] = _mm512_rol_epi64::<45>(last);
            last = t;
            let t = a[21];
            a[21] = _mm512_rol_epi64::<55>(last);
            last = t;
            let t = a[24];
            a[24] = _mm512_rol_epi64::<2>(last);
            last = t;
            let t = a[4];
            a[4] = _mm512_rol_epi64::<14>(last);
            last = t;
            let t = a[15];
            a[15] = _mm512_rol_epi64::<27>(last);
            last = t;
            let t = a[23];
            a[23] = _mm512_rol_epi64::<41>(last);
            last = t;
            let t = a[19];
            a[19] = _mm512_rol_epi64::<56>(last);
            last = t;
            let t = a[13];
            a[13] = _mm512_rol_epi64::<8>(last);
            last = t;
            let t = a[12];
            a[12] = _mm512_rol_epi64::<25>(last);
            last = t;
            let t = a[2];
            a[2] = _mm512_rol_epi64::<43>(last);
            last = t;
            let t = a[20];
            a[20] = _mm512_rol_epi64::<62>(last);
            last = t;
            let t = a[14];
            a[14] = _mm512_rol_epi64::<18>(last);
            last = t;
            let t = a[22];
            a[22] = _mm512_rol_epi64::<39>(last);
            last = t;
            let t = a[9];
            a[9] = _mm512_rol_epi64::<61>(last);
            last = t;
            let t = a[6];
            a[6] = _mm512_rol_epi64::<20>(last);
            last = t;
            a[1] = _mm512_rol_epi64::<44>(last);

            // Chi: a[x] ^= (!a[x+1]) & a[x+2] via vpternlogq (0xD2).
            for row in 0..5 {
                let y = row * 5;
                let r0 = a[y];
                let r1 = a[y + 1];
                let r2 = a[y + 2];
                let r3 = a[y + 3];
                let r4 = a[y + 4];
                a[y] = _mm512_ternarylogic_epi64::<0xD2>(r0, r1, r2);
                a[y + 1] = _mm512_ternarylogic_epi64::<0xD2>(r1, r2, r3);
                a[y + 2] = _mm512_ternarylogic_epi64::<0xD2>(r2, r3, r4);
                a[y + 3] = _mm512_ternarylogic_epi64::<0xD2>(r3, r4, r0);
                a[y + 4] = _mm512_ternarylogic_epi64::<0xD2>(r4, r0, r1);
            }

            // Iota.
            a[0] = _mm512_xor_si512(a[0], _mm512_set1_epi64(rc as i64));
        }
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

    /// Hashes `count` (2..=8) padded messages with potentially different block counts (1..=4),
    /// ordered descending by block count.
    ///
    /// # Safety
    /// For every `i < count`, `base_ptrs[i]` must be valid for `block_counts[i] * RATE_WORDS`
    /// `u64` reads.
    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn keccak_mixed_x8(
        base_ptrs: &[*const u64; 8],
        block_counts: &[u8; 8],
        count: usize,
        out: &mut [B256; 8],
    ) {
        let max_blocks = block_counts[0] as usize;
        let zero = _mm512_setzero_si512();
        let mut state = [zero; 25];

        for blk in 0..max_blocks {
            let mut ptrs = [ZERO_BLOCK.0.as_ptr(); 8];
            let mut any_finishing = false;
            for i in 0..count {
                let bc = block_counts[i] as usize;
                if blk < bc {
                    // SAFETY: Precondition guarantees `base_ptrs[i]` has `bc * RATE_WORDS`
                    // valid `u64`s, and `blk < bc`.
                    ptrs[i] = unsafe { base_ptrs[i].add(blk * RATE_WORDS) };
                    if blk + 1 == bc {
                        any_finishing = true;
                    }
                }
            }
            // SAFETY: Every pointer in `ptrs` points to either a valid 17-word block or
            // `ZERO_BLOCK`.
            unsafe { absorb_block_x8(&mut state, &ptrs, blk == 0) };
            keccak_f1600_x8(&mut state);
            if any_finishing {
                let mut snap = [B256::ZERO; 8];
                squeeze_x8(&state, &mut snap);
                for i in 0..count {
                    if block_counts[i] as usize == blk + 1 {
                        out[i] = snap[i];
                    }
                }
            }
        }
    }
}

#[cfg(all(target_arch = "x86_64", target_endian = "little"))]
mod avx2 {
    use super::{RATE_WORDS, RC, ZERO_BLOCK};
    use alloy_primitives::B256;
    use core::arch::x86_64::*;

    macro_rules! rol256 {
        ($x:expr, $r:expr) => {
            _mm256_or_si256(_mm256_slli_epi64::<{ $r }>($x), _mm256_srli_epi64::<{ 64 - $r }>($x))
        };
    }

    /// 4-way Keccak-f\[1600\] permutation using AVX2.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn keccak_f1600_x4(a: &mut [__m256i; 25]) {
        for &rc in &RC {
            let c0 = _mm256_xor_si256(
                _mm256_xor_si256(_mm256_xor_si256(a[0], a[5]), _mm256_xor_si256(a[10], a[15])),
                a[20],
            );
            let c1 = _mm256_xor_si256(
                _mm256_xor_si256(_mm256_xor_si256(a[1], a[6]), _mm256_xor_si256(a[11], a[16])),
                a[21],
            );
            let c2 = _mm256_xor_si256(
                _mm256_xor_si256(_mm256_xor_si256(a[2], a[7]), _mm256_xor_si256(a[12], a[17])),
                a[22],
            );
            let c3 = _mm256_xor_si256(
                _mm256_xor_si256(_mm256_xor_si256(a[3], a[8]), _mm256_xor_si256(a[13], a[18])),
                a[23],
            );
            let c4 = _mm256_xor_si256(
                _mm256_xor_si256(_mm256_xor_si256(a[4], a[9]), _mm256_xor_si256(a[14], a[19])),
                a[24],
            );

            let d0 = _mm256_xor_si256(c4, rol256!(c1, 1));
            let d1 = _mm256_xor_si256(c0, rol256!(c2, 1));
            let d2 = _mm256_xor_si256(c1, rol256!(c3, 1));
            let d3 = _mm256_xor_si256(c2, rol256!(c4, 1));
            let d4 = _mm256_xor_si256(c3, rol256!(c0, 1));

            for y in (0..25).step_by(5) {
                a[y] = _mm256_xor_si256(a[y], d0);
                a[y + 1] = _mm256_xor_si256(a[y + 1], d1);
                a[y + 2] = _mm256_xor_si256(a[y + 2], d2);
                a[y + 3] = _mm256_xor_si256(a[y + 3], d3);
                a[y + 4] = _mm256_xor_si256(a[y + 4], d4);
            }

            let mut last = a[1];
            let t = a[10];
            a[10] = rol256!(last, 1);
            last = t;
            let t = a[7];
            a[7] = rol256!(last, 3);
            last = t;
            let t = a[11];
            a[11] = rol256!(last, 6);
            last = t;
            let t = a[17];
            a[17] = rol256!(last, 10);
            last = t;
            let t = a[18];
            a[18] = rol256!(last, 15);
            last = t;
            let t = a[3];
            a[3] = rol256!(last, 21);
            last = t;
            let t = a[5];
            a[5] = rol256!(last, 28);
            last = t;
            let t = a[16];
            a[16] = rol256!(last, 36);
            last = t;
            let t = a[8];
            a[8] = rol256!(last, 45);
            last = t;
            let t = a[21];
            a[21] = rol256!(last, 55);
            last = t;
            let t = a[24];
            a[24] = rol256!(last, 2);
            last = t;
            let t = a[4];
            a[4] = rol256!(last, 14);
            last = t;
            let t = a[15];
            a[15] = rol256!(last, 27);
            last = t;
            let t = a[23];
            a[23] = rol256!(last, 41);
            last = t;
            let t = a[19];
            a[19] = rol256!(last, 56);
            last = t;
            let t = a[13];
            a[13] = rol256!(last, 8);
            last = t;
            let t = a[12];
            a[12] = rol256!(last, 25);
            last = t;
            let t = a[2];
            a[2] = rol256!(last, 43);
            last = t;
            let t = a[20];
            a[20] = rol256!(last, 62);
            last = t;
            let t = a[14];
            a[14] = rol256!(last, 18);
            last = t;
            let t = a[22];
            a[22] = rol256!(last, 39);
            last = t;
            let t = a[9];
            a[9] = rol256!(last, 61);
            last = t;
            let t = a[6];
            a[6] = rol256!(last, 20);
            last = t;
            a[1] = rol256!(last, 44);

            for row in 0..5 {
                let y = row * 5;
                let r0 = a[y];
                let r1 = a[y + 1];
                let r2 = a[y + 2];
                let r3 = a[y + 3];
                let r4 = a[y + 4];
                a[y] = _mm256_xor_si256(r0, _mm256_andnot_si256(r1, r2));
                a[y + 1] = _mm256_xor_si256(r1, _mm256_andnot_si256(r2, r3));
                a[y + 2] = _mm256_xor_si256(r2, _mm256_andnot_si256(r3, r4));
                a[y + 3] = _mm256_xor_si256(r3, _mm256_andnot_si256(r4, r0));
                a[y + 4] = _mm256_xor_si256(r4, _mm256_andnot_si256(r0, r1));
            }

            a[0] = _mm256_xor_si256(a[0], _mm256_set1_epi64x(rc as i64));
        }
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

    /// # Safety
    /// For every `i < count`, `base_ptrs[i]` must be valid for `block_counts[i] * RATE_WORDS`
    /// `u64` reads.
    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn keccak_mixed_x4(
        base_ptrs: &[*const u64; 8],
        block_counts: &[u8; 8],
        count: usize,
        out: &mut [B256; 8],
    ) {
        let max_blocks = block_counts[0] as usize;
        let zero = _mm256_setzero_si256();
        let mut state = [zero; 25];

        for blk in 0..max_blocks {
            let mut ptrs = [ZERO_BLOCK.0.as_ptr(); 4];
            let mut any_finishing = false;
            for i in 0..count {
                let bc = block_counts[i] as usize;
                if blk < bc {
                    // SAFETY: Precondition guarantees `base_ptrs[i]` has `bc * RATE_WORDS`
                    // valid `u64`s.
                    ptrs[i] = unsafe { base_ptrs[i].add(blk * RATE_WORDS) };
                    if blk + 1 == bc {
                        any_finishing = true;
                    }
                }
            }
            // SAFETY: Every pointer in `ptrs` points to a valid 17-word block or `ZERO_BLOCK`.
            unsafe { absorb_block_x4(&mut state, &ptrs, blk == 0) };
            keccak_f1600_x4(&mut state);
            if any_finishing {
                let mut snap = [B256::ZERO; 8];
                squeeze_x4(&state, &mut snap);
                for i in 0..count {
                    if block_counts[i] as usize == blk + 1 {
                        out[i] = snap[i];
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_rlp::Encodable;
    use reth_trie_common::{ExtensionNodeRef, LeafNodeRef, RlpNode};

    fn test_payload(seed: usize, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| ((seed.wrapping_mul(131) ^ i.wrapping_mul(37) ^ (i >> 3)) & 0xff) as u8)
            .collect()
    }

    fn verify_backend(backend: SimdBackend) {
        let mut lengths: Vec<usize> = (0..=150).collect();
        lengths.extend([
            200, 270, 271, 272, 273, 350, 406, 407, 408, 409, 500, 532, 542, 543, 544, 545, 600,
        ]);

        // 1. Uniform-length batches for every length.
        for &len in &lengths {
            let mut batcher = KeccakBatcher::<usize>::with_backend(backend);
            let inputs: Vec<Vec<u8>> = (0..11).map(|i| test_payload(i + len * 17, len)).collect();
            let mut results = vec![None; inputs.len()];
            for (i, msg) in inputs.iter().enumerate() {
                batcher.push(msg, i, &mut |idx, hash| {
                    assert!(results[idx].is_none());
                    results[idx] = Some(hash);
                });
            }
            batcher.flush(&mut |idx, hash| {
                assert!(results[idx].is_none());
                results[idx] = Some(hash);
            });
            for (i, msg) in inputs.iter().enumerate() {
                assert_eq!(
                    results[i],
                    Some(keccak256(msg)),
                    "mismatch for backend={backend:?} len={len} i={i}"
                );
            }
        }

        // 2. Mixed-length batches of sizes 1..=35 to cover all flush packing paths.
        for count in 1..=35 {
            let mut batcher = KeccakBatcher::<usize>::with_backend(backend);
            let inputs: Vec<Vec<u8>> = (0..count)
                .map(|i| {
                    let len = lengths[(i * 7 + count * 3) % lengths.len()];
                    test_payload(i * 29 + count, len)
                })
                .collect();
            let mut results = vec![None; count];
            for (i, msg) in inputs.iter().enumerate() {
                batcher.push(msg, i, &mut |idx, hash| {
                    assert!(results[idx].is_none());
                    results[idx] = Some(hash);
                });
            }
            batcher.flush(&mut |idx, hash| {
                assert!(results[idx].is_none());
                results[idx] = Some(hash);
            });
            for (i, msg) in inputs.iter().enumerate() {
                assert_eq!(
                    results[i],
                    Some(keccak256(msg)),
                    "mixed mismatch for backend={backend:?} count={count} i={i} len={}",
                    msg.len()
                );
            }
        }
    }

    #[test]
    fn batcher_matches_scalar_keccak_across_all_lengths() {
        verify_backend(SimdBackend::Scalar);
        #[cfg(all(target_arch = "x86_64", target_endian = "little"))]
        {
            if std::arch::is_x86_feature_detected!("avx2") {
                verify_backend(SimdBackend::Avx2);
            }
            if std::arch::is_x86_feature_detected!("avx512f") {
                verify_backend(SimdBackend::Avx512);
            }
        }
    }

    #[test]
    fn direct_leaf_and_extension_rlp_match_reference() {
        let mut stack_leaf = [0u8; 136];
        let mut spill = Vec::new();
        let mut stack_ext = [0u8; 80];
        let mut ref_buf = Vec::new();

        for key_len in 0..=64 {
            let raw_nibbles: Vec<u8> = (0..key_len).map(|i| ((i * 5 + 3) & 0xf) as u8).collect();
            let key = Nibbles::from_nibbles_unchecked(raw_nibbles);

            for val in [
                vec![],
                vec![0x00],
                vec![0x7f],
                vec![0x80],
                vec![0xff],
                vec![1, 2, 3, 4],
                vec![0xab; 32],
                vec![0xcd; 55],
                vec![0xef; 56],
                vec![0x42; 200],
            ] {
                ref_buf.clear();
                LeafNodeRef { key: &key, value: &val }.encode(&mut ref_buf);
                let direct = encode_leaf_rlp(&key, &val, &mut stack_leaf, &mut spill);
                assert_eq!(
                    direct,
                    ref_buf.as_slice(),
                    "leaf mismatch key_len={key_len} val_len={}",
                    val.len()
                );
            }

            for child in [
                RlpNode::from_raw(&[0xc2, 0x01, 0x02]).unwrap(),
                RlpNode::word_rlp(&B256::repeat_byte(0x7a)),
            ] {
                ref_buf.clear();
                ExtensionNodeRef::new(&key, &child).encode(&mut ref_buf);
                let direct = encode_extension_rlp(&key, &child, &mut stack_ext);
                assert_eq!(direct, ref_buf.as_slice(), "ext mismatch key_len={key_len}");
            }
        }
    }
}
