//! Lane-refill multi-buffer Keccak-256 for batches of independent messages.
//!
//! Based on the mbkeccak multi-buffer implementation: W interleaved `Keccak-f[1600]` states, one
//! per SIMD lane, where a lane is refilled with the next message as soon as its current one
//! finishes, so mixed-length batches keep every lane busy. Messages are fed longest-first so the
//! final partially filled permutations are short.

// Lane and word indices address several parallel arrays at once here.
#![allow(clippy::needless_range_loop)]

use super::{RATE_BYTES, RATE_WORDS, RC};
use alloy_primitives::B256;
use core::arch::x86_64::*;

/// One `Keccak-f[1600]` round (theta, rho, pi, chi; iota is done by the caller), with theta applied
/// and rho/chi computed one destination row at a time to keep register pressure low.
macro_rules! keccak_round_rmd {
    ($a:ident, $xor3:ident, $xor:ident, $chi:ident, $rol:ident) => {{
        let c0 = $xor3!($xor3!($a[0], $a[5], $a[10]), $a[15], $a[20]);
        let c1 = $xor3!($xor3!($a[1], $a[6], $a[11]), $a[16], $a[21]);
        let c2 = $xor3!($xor3!($a[2], $a[7], $a[12]), $a[17], $a[22]);
        let c3 = $xor3!($xor3!($a[3], $a[8], $a[13]), $a[18], $a[23]);
        let c4 = $xor3!($xor3!($a[4], $a[9], $a[14]), $a[19], $a[24]);
        let d0 = $xor!(c4, $rol!(c1, 1));
        let d1 = $xor!(c0, $rol!(c2, 1));
        let d2 = $xor!(c1, $rol!(c3, 1));
        let d3 = $xor!(c2, $rol!(c4, 1));
        let d4 = $xor!(c3, $rol!(c0, 1));
        let b0 = $xor!($a[0], d0);
        let b1 = $rol!($xor!($a[6], d1), 44);
        let b2 = $rol!($xor!($a[12], d2), 43);
        let b3 = $rol!($xor!($a[18], d3), 21);
        let b4 = $rol!($xor!($a[24], d4), 14);
        let e0 = $chi!(b0, b1, b2);
        let e1 = $chi!(b1, b2, b3);
        let e2 = $chi!(b2, b3, b4);
        let e3 = $chi!(b3, b4, b0);
        let e4 = $chi!(b4, b0, b1);
        let b5 = $rol!($xor!($a[3], d3), 28);
        let b6 = $rol!($xor!($a[9], d4), 20);
        let b7 = $rol!($xor!($a[10], d0), 3);
        let b8 = $rol!($xor!($a[16], d1), 45);
        let b9 = $rol!($xor!($a[22], d2), 61);
        let e5 = $chi!(b5, b6, b7);
        let e6 = $chi!(b6, b7, b8);
        let e7 = $chi!(b7, b8, b9);
        let e8 = $chi!(b8, b9, b5);
        let e9 = $chi!(b9, b5, b6);
        let b10 = $rol!($xor!($a[1], d1), 1);
        let b11 = $rol!($xor!($a[7], d2), 6);
        let b12 = $rol!($xor!($a[13], d3), 25);
        let b13 = $rol!($xor!($a[19], d4), 8);
        let b14 = $rol!($xor!($a[20], d0), 18);
        let e10 = $chi!(b10, b11, b12);
        let e11 = $chi!(b11, b12, b13);
        let e12 = $chi!(b12, b13, b14);
        let e13 = $chi!(b13, b14, b10);
        let e14 = $chi!(b14, b10, b11);
        let b15 = $rol!($xor!($a[4], d4), 27);
        let b16 = $rol!($xor!($a[5], d0), 36);
        let b17 = $rol!($xor!($a[11], d1), 10);
        let b18 = $rol!($xor!($a[17], d2), 15);
        let b19 = $rol!($xor!($a[23], d3), 56);
        let e15 = $chi!(b15, b16, b17);
        let e16 = $chi!(b16, b17, b18);
        let e17 = $chi!(b17, b18, b19);
        let e18 = $chi!(b18, b19, b15);
        let e19 = $chi!(b19, b15, b16);
        let b20 = $rol!($xor!($a[2], d2), 62);
        let b21 = $rol!($xor!($a[8], d3), 55);
        let b22 = $rol!($xor!($a[14], d4), 39);
        let b23 = $rol!($xor!($a[15], d0), 41);
        let b24 = $rol!($xor!($a[21], d1), 2);
        let e20 = $chi!(b20, b21, b22);
        let e21 = $chi!(b21, b22, b23);
        let e22 = $chi!(b22, b23, b24);
        let e23 = $chi!(b23, b24, b20);
        let e24 = $chi!(b24, b20, b21);
        $a[0] = e0;
        $a[1] = e1;
        $a[2] = e2;
        $a[3] = e3;
        $a[4] = e4;
        $a[5] = e5;
        $a[6] = e6;
        $a[7] = e7;
        $a[8] = e8;
        $a[9] = e9;
        $a[10] = e10;
        $a[11] = e11;
        $a[12] = e12;
        $a[13] = e13;
        $a[14] = e14;
        $a[15] = e15;
        $a[16] = e16;
        $a[17] = e17;
        $a[18] = e18;
        $a[19] = e19;
        $a[20] = e20;
        $a[21] = e21;
        $a[22] = e22;
        $a[23] = e23;
        $a[24] = e24;
    }};
}

pub(super) use keccak_round_rmd;

/// W interleaved Keccak states: `0[i][j]` is lane word `i` of message slot `j`.
#[repr(C, align(64))]
pub(super) struct State<const W: usize>(pub(super) [[u64; W]; 25]);

/// Block-count buckets used for longest-first feeding; the last one holds everything larger.
const BUCKETS: usize = 5;

#[inline(always)]
const fn bucket(len: usize) -> usize {
    let b = len / RATE_BYTES;
    if b >= BUCKETS - 1 {
        BUCKETS - 1
    } else {
        b
    }
}

/// Batches at least this large are fed in input order: the drain at the end is negligible next to
/// the total, and scanning buckets would cost more than it saves.
const ORDERED_MIN: usize = 256;

/// Yields input indices from the largest block-count bucket to the smallest (small batches), or
/// in input order (large batches), without allocating.
struct Feeder<'a, T> {
    inputs: &'a [T],
    ordered: bool,
    bucket: usize,
    pos: usize,
    /// Number of inputs in each bucket not yet yielded (small batches only).
    left: [usize; BUCKETS],
}

impl<'a, T: AsRef<[u8]>> Feeder<'a, T> {
    #[inline]
    fn new(inputs: &'a [T]) -> Self {
        let mut left = [0; BUCKETS];
        let ordered = inputs.len() >= ORDERED_MIN;
        if !ordered {
            for input in inputs {
                left[bucket(input.as_ref().len())] += 1;
            }
        }
        let mut feeder = Self { inputs, ordered, bucket: BUCKETS - 1, pos: 0, left };
        if !ordered {
            feeder.skip_empty();
        }
        feeder
    }

    #[inline]
    const fn skip_empty(&mut self) {
        while self.bucket > 0 && self.left[self.bucket] == 0 {
            self.bucket -= 1;
            self.pos = 0;
        }
    }

    #[inline]
    fn next(&mut self) -> Option<usize> {
        if self.ordered {
            let i = self.pos;
            if i < self.inputs.len() {
                self.pos += 1;
                return Some(i);
            }
            return None;
        }
        if self.left[self.bucket] == 0 {
            return None;
        }
        while bucket(self.inputs[self.pos].as_ref().len()) != self.bucket {
            self.pos += 1;
        }
        let i = self.pos;
        self.pos += 1;
        self.left[self.bucket] -= 1;
        if self.left[self.bucket] == 0 {
            self.skip_empty();
        }
        Some(i)
    }
}

const NONE: usize = usize::MAX;

#[inline(always)]
fn load(b: &[u8], w: usize) -> u64 {
    u64::from_le_bytes(b[w * 8..w * 8 + 8].try_into().unwrap())
}

#[inline(always)]
fn store_digest<const W: usize>(st: &State<W>, j: usize, out: &mut B256) {
    for w in 0..4 {
        out.0[w * 8..w * 8 + 8].copy_from_slice(&st.0[w][j].to_le_bytes());
    }
}

/// Hashes every `inputs[i]` into `out[i]` with a W-lane permutation working on a state in
/// memory.
///
/// # Safety
///
/// `perm` must be safe to call on this CPU.
#[inline(always)]
pub(super) unsafe fn run<const W: usize, T: AsRef<[u8]>>(
    inputs: &[T],
    out: &mut [B256],
    perm: unsafe fn(&mut State<W>),
) {
    debug_assert_eq!(inputs.len(), out.len());
    let mut st = State::<W>([[0u64; W]; 25]);
    let mut msg = [NONE; W];
    let mut off = [0usize; W];
    let mut last = [false; W];
    let mut feeder = Feeder::new(inputs);
    let mut pad;
    loop {
        let mut active = 0;
        for j in 0..W {
            let fresh = msg[j] == NONE;
            if fresh {
                match feeder.next() {
                    Some(i) => {
                        msg[j] = i;
                        off[j] = 0;
                    }
                    None => continue,
                }
            }
            active += 1;
            let m = inputs[msg[j]].as_ref();
            let rest = &m[off[j]..];
            let block: &[u8] = if rest.len() >= RATE_BYTES {
                off[j] += RATE_BYTES;
                rest
            } else {
                pad = [0u8; RATE_BYTES];
                pad[..rest.len()].copy_from_slice(rest);
                pad[rest.len()] ^= 0x01;
                pad[RATE_BYTES - 1] ^= 0x80;
                last[j] = true;
                &pad
            };
            if fresh {
                for w in 0..RATE_WORDS {
                    st.0[w][j] = load(block, w);
                }
                for w in RATE_WORDS..25 {
                    st.0[w][j] = 0;
                }
            } else {
                for w in 0..RATE_WORDS {
                    st.0[w][j] ^= load(block, w);
                }
            }
        }
        if active == 0 {
            break;
        }
        // SAFETY: the caller guarantees `perm` runs on this CPU.
        unsafe { perm(&mut st) };
        for j in 0..W {
            if last[j] {
                store_digest(&st, j, &mut out[msg[j]]);
                last[j] = false;
                msg[j] = NONE;
            }
        }
    }
}

/// Body of the 8-lane AVX-512 permutation on a local `[__m512i; 25]`: ternary logic for theta and
/// chi, native 64-bit rotates.
macro_rules! perm8_body {
    ($a:ident) => {{
        macro_rules! xor3 {
            ($x:expr, $y:expr, $z:expr) => {
                _mm512_ternarylogic_epi64::<0x96>($x, $y, $z)
            };
        }
        macro_rules! xor {
            ($x:expr, $y:expr) => {
                _mm512_xor_si512($x, $y)
            };
        }
        macro_rules! chi {
            ($x:expr, $y:expr, $z:expr) => {
                _mm512_ternarylogic_epi64::<0xD2>($x, $y, $z)
            };
        }
        macro_rules! rol {
            ($x:expr, $n:literal) => {
                _mm512_rol_epi64::<$n>($x)
            };
        }
        for rc in RC {
            keccak_round_rmd!($a, xor3, xor, chi, rol);
            $a[0] = _mm512_xor_si512($a[0], _mm512_set1_epi64(rc as i64));
        }
    }};
}
pub(super) use perm8_body;

/// Body of the 4-lane AVX2 permutation on a local `[__m256i; 25]`: byte shuffles for the rotates
/// by 8 and 56, shift pairs for the rest.
macro_rules! perm4_avx2_body {
    ($a:ident) => {{
        let rot8 = _mm256_setr_epi8(
            7, 0, 1, 2, 3, 4, 5, 6, 15, 8, 9, 10, 11, 12, 13, 14, 7, 0, 1, 2, 3, 4, 5, 6, 15, 8, 9,
            10, 11, 12, 13, 14,
        );
        let rot56 = _mm256_setr_epi8(
            1, 2, 3, 4, 5, 6, 7, 0, 9, 10, 11, 12, 13, 14, 15, 8, 1, 2, 3, 4, 5, 6, 7, 0, 9, 10,
            11, 12, 13, 14, 15, 8,
        );
        macro_rules! xor {
            ($x:expr, $y:expr) => {
                _mm256_xor_si256($x, $y)
            };
        }
        macro_rules! xor3 {
            ($x:expr, $y:expr, $z:expr) => {
                _mm256_xor_si256(_mm256_xor_si256($x, $y), $z)
            };
        }
        macro_rules! chi {
            ($x:expr, $y:expr, $z:expr) => {
                _mm256_xor_si256($x, _mm256_andnot_si256($y, $z))
            };
        }
        macro_rules! rol {
            ($x:expr, 8) => {
                _mm256_shuffle_epi8($x, rot8)
            };
            ($x:expr, 56) => {
                _mm256_shuffle_epi8($x, rot56)
            };
            ($x:expr, $n:literal) => {{
                let v = $x;
                _mm256_or_si256(_mm256_slli_epi64::<$n>(v), _mm256_srli_epi64::<{ 64 - $n }>(v))
            }};
        }
        for rc in RC {
            keccak_round_rmd!($a, xor3, xor, chi, rol);
            $a[0] = _mm256_xor_si256($a[0], _mm256_set1_epi64x(rc as i64));
        }
    }};
}
pub(super) use perm4_avx2_body;

/// 4 states in 256-bit registers with AVX-512VL ternary logic and rotates.
///
/// # Safety
///
/// The CPU must support AVX-512F and AVX-512VL.
#[target_feature(enable = "avx512f,avx512vl")]
pub(super) unsafe fn perm_avx512vl4(st: &mut State<4>) {
    macro_rules! xor3 {
        ($x:expr, $y:expr, $z:expr) => {
            _mm256_ternarylogic_epi64::<0x96>($x, $y, $z)
        };
    }
    macro_rules! xor {
        ($x:expr, $y:expr) => {
            _mm256_xor_si256($x, $y)
        };
    }
    macro_rules! chi {
        ($x:expr, $y:expr, $z:expr) => {
            _mm256_ternarylogic_epi64::<0xD2>($x, $y, $z)
        };
    }
    macro_rules! rol {
        ($x:expr, $n:literal) => {
            _mm256_rol_epi64::<$n>($x)
        };
    }
    let p = st.0.as_mut_ptr().cast::<__m256i>();
    let mut a = [_mm256_setzero_si256(); 25];
    for (i, v) in a.iter_mut().enumerate() {
        // SAFETY: `State<4>` is 64-byte aligned and holds 25 rows of 32 bytes.
        *v = unsafe { _mm256_load_si256(p.add(i)) };
    }
    for rc in RC {
        keccak_round_rmd!(a, xor3, xor, chi, rol);
        a[0] = _mm256_xor_si256(a[0], _mm256_set1_epi64x(rc as i64));
    }
    for (i, v) in a.iter().enumerate() {
        // SAFETY: as above.
        unsafe { _mm256_store_si256(p.add(i), *v) };
    }
}

/// 4 states in 256-bit registers with plain AVX2.
///
/// # Safety
///
/// The CPU must support AVX2.
#[target_feature(enable = "avx2")]
pub(super) unsafe fn perm_avx2(st: &mut State<4>) {
    let p = st.0.as_mut_ptr().cast::<__m256i>();
    let mut a = [_mm256_setzero_si256(); 25];
    for (i, v) in a.iter_mut().enumerate() {
        // SAFETY: `State<4>` is 64-byte aligned and holds 25 rows of 32 bytes.
        *v = unsafe { _mm256_load_si256(p.add(i)) };
    }
    perm4_avx2_body!(a);
    for (i, v) in a.iter().enumerate() {
        // SAFETY: as above.
        unsafe { _mm256_store_si256(p.add(i), *v) };
    }
}

#[inline(always)]
const fn low_mask(n: usize) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

/// Transposes 8 rows of 8 u64 words into 8 columns.
#[inline(always)]
fn transpose8(r: [__m512i; 8]) -> [__m512i; 8] {
    // SAFETY: only called from functions compiled with AVX-512F enabled.
    unsafe {
        let t0 = _mm512_unpacklo_epi64(r[0], r[1]);
        let t1 = _mm512_unpackhi_epi64(r[0], r[1]);
        let t2 = _mm512_unpacklo_epi64(r[2], r[3]);
        let t3 = _mm512_unpackhi_epi64(r[2], r[3]);
        let t4 = _mm512_unpacklo_epi64(r[4], r[5]);
        let t5 = _mm512_unpackhi_epi64(r[4], r[5]);
        let t6 = _mm512_unpacklo_epi64(r[6], r[7]);
        let t7 = _mm512_unpackhi_epi64(r[6], r[7]);
        let u0 = _mm512_shuffle_i64x2::<0x88>(t0, t2);
        let u1 = _mm512_shuffle_i64x2::<0xDD>(t0, t2);
        let u2 = _mm512_shuffle_i64x2::<0x88>(t1, t3);
        let u3 = _mm512_shuffle_i64x2::<0xDD>(t1, t3);
        let u4 = _mm512_shuffle_i64x2::<0x88>(t4, t6);
        let u5 = _mm512_shuffle_i64x2::<0xDD>(t4, t6);
        let u6 = _mm512_shuffle_i64x2::<0x88>(t5, t7);
        let u7 = _mm512_shuffle_i64x2::<0xDD>(t5, t7);
        [
            _mm512_shuffle_i64x2::<0x88>(u0, u4),
            _mm512_shuffle_i64x2::<0x88>(u2, u6),
            _mm512_shuffle_i64x2::<0x88>(u1, u5),
            _mm512_shuffle_i64x2::<0x88>(u3, u7),
            _mm512_shuffle_i64x2::<0xDD>(u0, u4),
            _mm512_shuffle_i64x2::<0xDD>(u2, u6),
            _mm512_shuffle_i64x2::<0xDD>(u1, u5),
            _mm512_shuffle_i64x2::<0xDD>(u3, u7),
        ]
    }
}

/// Per-slot message cursors of the AVX-512 driver.
struct Lanes {
    msg: [usize; 8],
    ptr: [*const u8; 8],
    rem: [usize; 8],
}

/// Next block of every slot, transposed into lane-word columns.
struct Blocks {
    cols: [__m512i; 17],
    /// Slots starting a new message with this block.
    fresh: u8,
    /// Slots whose message ends with this block.
    fin: u8,
    /// Slots with a block.
    act: u8,
}

/// Refills free slots and loads each slot's next block: masked byte loads (never reading past the
/// message), Keccak padding for final blocks, and two 8x8 transposes.
///
/// # Safety
///
/// The CPU must support AVX-512F, AVX-512BW and AVX-512VL.
#[inline(always)]
unsafe fn prep<T: AsRef<[u8]>>(
    lanes: &mut Lanes,
    feeder: &mut Feeder<'_, T>,
    inputs: &[T],
    b: &mut Blocks,
) {
    // SAFETY: the masked loads only touch bytes inside each message (`c` bytes from `p`, where
    // `p..p + rem` is the unread part of the message); the CPU features are guaranteed by the
    // caller.
    unsafe {
        let ones = _mm512_set1_epi8(1);
        let mut fresh: u8 = 0;
        let mut fin: u8 = 0;
        let mut act: u8 = 0;
        let mut lo = [_mm512_setzero_si512(); 8];
        let mut hi = [_mm512_setzero_si512(); 8];
        let mut tail = [0u64; 8];
        for j in 0..8 {
            if lanes.msg[j] == NONE {
                match feeder.next() {
                    Some(i) => {
                        let input = inputs[i].as_ref();
                        lanes.msg[j] = i;
                        lanes.ptr[j] = input.as_ptr();
                        lanes.rem[j] = input.len();
                        fresh |= 1 << j;
                    }
                    None => continue,
                }
            }
            act |= 1 << j;
            let n = lanes.rem[j];
            let p = lanes.ptr[j];
            let is_fin = n < RATE_BYTES;
            let c = if is_fin { n } else { RATE_BYTES };
            // Bytes of this block that come from the message; the rest are zero.
            let m0 = low_mask(c);
            let m1 = low_mask(c.saturating_sub(64));
            let m2 = low_mask(c.saturating_sub(128)) as u16;
            let mut r0 = _mm512_maskz_loadu_epi8(m0, p.cast());
            let mut r1 = _mm512_maskz_loadu_epi8(m1, p.wrapping_add(64).cast());
            let t = _mm_maskz_loadu_epi8(m2, p.wrapping_add(128).cast());
            let mut t = _mm_cvtsi128_si64(t) as u64;
            // Keccak padding: 0x01 after the message, 0x80 in the last byte of the block.
            let k0 = if is_fin && n < 64 { 1u64 << n } else { 0 };
            let k1 = if is_fin && (64..128).contains(&n) { 1u64 << (n - 64) } else { 0 };
            let k2 = if is_fin && n >= 128 { 1u64 << (8 * (n - 128)) } else { 0 };
            r0 = _mm512_mask_mov_epi8(r0, k0, ones);
            r1 = _mm512_mask_mov_epi8(r1, k1, ones);
            t |= k2 | ((is_fin as u64) << 63);
            lo[j] = r0;
            hi[j] = r1;
            tail[j] = t;
            fin |= (is_fin as u8) << j;
            lanes.ptr[j] = p.wrapping_add(c);
            lanes.rem[j] = n - c;
        }
        let c0 = transpose8(lo);
        let c1 = transpose8(hi);
        b.cols[..8].copy_from_slice(&c0);
        b.cols[8..16].copy_from_slice(&c1);
        b.cols[16] = _mm512_loadu_si512(tail.as_ptr().cast());
        b.fresh = fresh;
        b.fin = fin;
        b.act = act;
    }
}

/// Hashes every `inputs[i]` into `out[i]` on AVX-512, software-pipelined: the next blocks are
/// loaded and transposed before the current permutation runs (they do not depend on it), so the
/// out-of-order core overlaps that work with the permutation.
///
/// # Safety
///
/// The CPU must support AVX-512F, AVX-512BW and AVX-512VL.
#[target_feature(enable = "avx512f,avx512bw,avx512vl")]
pub(super) unsafe fn run_avx512<T: AsRef<[u8]>>(inputs: &[T], out: &mut [B256]) {
    debug_assert_eq!(inputs.len(), out.len());
    let mut feeder = Feeder::new(inputs);
    let mut lanes = Lanes { msg: [NONE; 8], ptr: [core::ptr::null(); 8], rem: [0; 8] };
    let mut b = Blocks { cols: [_mm512_setzero_si512(); 17], fresh: 0, fin: 0, act: 0 };
    let mut s = [_mm512_setzero_si512(); 25];
    // SAFETY: the caller guarantees the CPU features.
    unsafe { prep(&mut lanes, &mut feeder, inputs, &mut b) };
    while b.act != 0 {
        let keep: __mmask8 = !b.fresh;
        for w in 0..17 {
            s[w] = _mm512_mask_xor_epi64(b.cols[w], keep, s[w], b.cols[w]);
        }
        for w in 17..25 {
            s[w] = _mm512_maskz_mov_epi64(keep, s[w]);
        }
        let fin = b.fin;
        let msg = lanes.msg;
        let mut f = fin;
        while f != 0 {
            lanes.msg[f.trailing_zeros() as usize] = NONE;
            f &= f - 1;
        }
        // SAFETY: as above.
        unsafe { prep(&mut lanes, &mut feeder, inputs, &mut b) };
        perm8_body!(s);
        if fin != 0 {
            let mut buf = [[0u64; 8]; 4];
            for w in 0..4 {
                // SAFETY: `buf[w]` is 64 bytes.
                unsafe { _mm512_storeu_si512(buf[w].as_mut_ptr().cast(), s[w]) };
            }
            let mut f = fin;
            while f != 0 {
                let j = f.trailing_zeros() as usize;
                f &= f - 1;
                let o = &mut out[msg[j]];
                for w in 0..4 {
                    o.0[w * 8..w * 8 + 8].copy_from_slice(&buf[w][j].to_le_bytes());
                }
            }
        }
    }
}
