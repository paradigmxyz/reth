#![allow(unsafe_op_in_unsafe_fn)]
//! Batched Keccak-256 hashing using `x86_64` AVX-512 (8-way and 4-way) and AVX2 (4-way) SIMD,
//! with automatic runtime feature detection and scalar fallback.

use alloy_primitives::{keccak256, B256};

const RATE: usize = 136;

#[cfg(target_arch = "x86_64")]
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

#[cfg(target_arch = "x86_64")]
#[inline]
fn simd_level() -> u8 {
    use core::sync::atomic::{AtomicU8, Ordering};
    // 0 = uninit, 1 = scalar, 2 = avx2, 3 = avx512f + avx512vl
    static LEVEL: AtomicU8 = AtomicU8::new(0);
    let cached = LEVEL.load(Ordering::Relaxed);
    if cached != 0 {
        return cached;
    }
    let detected = if std::arch::is_x86_feature_detected!("avx512f") &&
        std::arch::is_x86_feature_detected!("avx512vl")
    {
        3
    } else if std::arch::is_x86_feature_detected!("avx2") {
        2
    } else {
        1
    };
    LEVEL.store(detected, Ordering::Relaxed);
    detected
}

/// Computes Keccak-256 for each `(start, len)` slice in `buf`, writing digests into `out`.
///
/// `ranges` and `out` must have the same length (up to 16).
#[inline]
pub(crate) fn batch_keccak256_ranges(buf: &[u8], ranges: &[(usize, usize)], out: &mut [B256]) {
    debug_assert_eq!(ranges.len(), out.len());
    let n = ranges.len();
    if n == 0 {
        return;
    }
    if n == 1 {
        let (start, len) = ranges[0];
        out[0] = keccak256(&buf[start..start + len]);
        return;
    }

    #[cfg(target_arch = "x86_64")]
    {
        let level = simd_level();
        if level >= 2 && n <= 16 {
            let mut short_idx = [0usize; 16];
            let mut short_cnt = 0usize;
            let mut long_idx = [0usize; 16];
            let mut long_cnt = 0usize;

            for (i, &(_, len)) in ranges.iter().enumerate() {
                if len < RATE {
                    short_idx[short_cnt] = i;
                    short_cnt += 1;
                } else {
                    long_idx[long_cnt] = i;
                    long_cnt += 1;
                }
            }

            let mut offset = 0usize;
            while short_cnt - offset >= 2 {
                let rem = short_cnt - offset;
                if level == 3 && rem >= 5 {
                    let k = rem.min(8);
                    // SAFETY: `level == 3` guarantees `avx512f` and `avx512vl` are supported.
                    unsafe {
                        keccak256_1block_8x_avx512(
                            buf,
                            ranges,
                            &short_idx[offset..offset + k],
                            out,
                        );
                    }
                    offset += k;
                } else {
                    let k = rem.min(4);
                    if level == 3 {
                        // SAFETY: `level == 3` guarantees `avx512f` and `avx512vl` are supported.
                        unsafe {
                            keccak256_1block_4x_avx512vl(
                                buf,
                                ranges,
                                &short_idx[offset..offset + k],
                                out,
                            );
                        }
                    } else {
                        // SAFETY: `level >= 2` guarantees `avx2` is supported.
                        unsafe {
                            keccak256_1block_4x_avx2(
                                buf,
                                ranges,
                                &short_idx[offset..offset + k],
                                out,
                            );
                        }
                    }
                    offset += k;
                }
            }
            if offset < short_cnt {
                let idx = short_idx[offset];
                let (start, len) = ranges[idx];
                out[idx] = keccak256(&buf[start..start + len]);
            }

            let mut offset = 0usize;
            while long_cnt - offset >= 2 {
                let rem = long_cnt - offset;
                if level == 3 && rem >= 5 {
                    let k = rem.min(8);
                    // SAFETY: `level == 3` guarantees `avx512f` and `avx512vl` are supported.
                    unsafe {
                        keccak256_multi_8x_avx512(buf, ranges, &long_idx[offset..offset + k], out);
                    }
                    offset += k;
                } else {
                    let k = rem.min(4);
                    if level == 3 {
                        // SAFETY: `level == 3` guarantees `avx512f` and `avx512vl` are supported.
                        unsafe {
                            keccak256_multi_4x_avx512vl(
                                buf,
                                ranges,
                                &long_idx[offset..offset + k],
                                out,
                            );
                        }
                    } else {
                        // SAFETY: `level >= 2` guarantees `avx2` is supported.
                        unsafe {
                            keccak256_multi_4x_avx2(
                                buf,
                                ranges,
                                &long_idx[offset..offset + k],
                                out,
                            );
                        }
                    }
                    offset += k;
                }
            }
            if offset < long_cnt {
                let idx = long_idx[offset];
                let (start, len) = ranges[idx];
                out[idx] = keccak256(&buf[start..start + len]);
            }
            return;
        }
    }

    for (i, &(start, len)) in ranges.iter().enumerate() {
        out[i] = keccak256(&buf[start..start + len]);
    }
}

#[cfg(target_arch = "x86_64")]
macro_rules! keccak_f1600_avx512_body {
    ($a:ident, $xor:ident, $tern:ident, $rol:ident, $set1:ident) => {{
        for &rc in &RC {
            // Theta
            let c0 = $tern::<0x96>($tern::<0x96>($a[0], $a[5], $a[10]), $a[15], $a[20]);
            let c1 = $tern::<0x96>($tern::<0x96>($a[1], $a[6], $a[11]), $a[16], $a[21]);
            let c2 = $tern::<0x96>($tern::<0x96>($a[2], $a[7], $a[12]), $a[17], $a[22]);
            let c3 = $tern::<0x96>($tern::<0x96>($a[3], $a[8], $a[13]), $a[18], $a[23]);
            let c4 = $tern::<0x96>($tern::<0x96>($a[4], $a[9], $a[14]), $a[19], $a[24]);

            let d0 = $xor(c4, $rol::<1>(c1));
            let d1 = $xor(c0, $rol::<1>(c2));
            let d2 = $xor(c1, $rol::<1>(c3));
            let d3 = $xor(c2, $rol::<1>(c4));
            let d4 = $xor(c3, $rol::<1>(c0));

            $a[0] = $xor($a[0], d0);
            $a[5] = $xor($a[5], d0);
            $a[10] = $xor($a[10], d0);
            $a[15] = $xor($a[15], d0);
            $a[20] = $xor($a[20], d0);

            $a[1] = $xor($a[1], d1);
            $a[6] = $xor($a[6], d1);
            $a[11] = $xor($a[11], d1);
            $a[16] = $xor($a[16], d1);
            $a[21] = $xor($a[21], d1);

            $a[2] = $xor($a[2], d2);
            $a[7] = $xor($a[7], d2);
            $a[12] = $xor($a[12], d2);
            $a[17] = $xor($a[17], d2);
            $a[22] = $xor($a[22], d2);

            $a[3] = $xor($a[3], d3);
            $a[8] = $xor($a[8], d3);
            $a[13] = $xor($a[13], d3);
            $a[18] = $xor($a[18], d3);
            $a[23] = $xor($a[23], d3);

            $a[4] = $xor($a[4], d4);
            $a[9] = $xor($a[9], d4);
            $a[14] = $xor($a[14], d4);
            $a[19] = $xor($a[19], d4);
            $a[24] = $xor($a[24], d4);

            // Rho and Pi
            let mut cur = $a[1];
            let mut next = $a[10];
            $a[10] = $rol::<1>(cur);
            cur = next;
            next = $a[7];
            $a[7] = $rol::<3>(cur);
            cur = next;
            next = $a[11];
            $a[11] = $rol::<6>(cur);
            cur = next;
            next = $a[17];
            $a[17] = $rol::<10>(cur);
            cur = next;
            next = $a[18];
            $a[18] = $rol::<15>(cur);
            cur = next;
            next = $a[3];
            $a[3] = $rol::<21>(cur);
            cur = next;
            next = $a[5];
            $a[5] = $rol::<28>(cur);
            cur = next;
            next = $a[16];
            $a[16] = $rol::<36>(cur);
            cur = next;
            next = $a[8];
            $a[8] = $rol::<45>(cur);
            cur = next;
            next = $a[21];
            $a[21] = $rol::<55>(cur);
            cur = next;
            next = $a[24];
            $a[24] = $rol::<2>(cur);
            cur = next;
            next = $a[4];
            $a[4] = $rol::<14>(cur);
            cur = next;
            next = $a[15];
            $a[15] = $rol::<27>(cur);
            cur = next;
            next = $a[23];
            $a[23] = $rol::<41>(cur);
            cur = next;
            next = $a[19];
            $a[19] = $rol::<56>(cur);
            cur = next;
            next = $a[13];
            $a[13] = $rol::<8>(cur);
            cur = next;
            next = $a[12];
            $a[12] = $rol::<25>(cur);
            cur = next;
            next = $a[2];
            $a[2] = $rol::<43>(cur);
            cur = next;
            next = $a[20];
            $a[20] = $rol::<62>(cur);
            cur = next;
            next = $a[14];
            $a[14] = $rol::<18>(cur);
            cur = next;
            next = $a[22];
            $a[22] = $rol::<39>(cur);
            cur = next;
            next = $a[9];
            $a[9] = $rol::<61>(cur);
            cur = next;
            next = $a[6];
            $a[6] = $rol::<20>(cur);
            cur = next;
            $a[1] = $rol::<44>(cur);

            // Chi
            for row in (0..25).step_by(5) {
                let t0 = $a[row];
                let t1 = $a[row + 1];
                let t2 = $a[row + 2];
                let t3 = $a[row + 3];
                let t4 = $a[row + 4];
                $a[row] = $tern::<0xD2>(t0, t1, t2);
                $a[row + 1] = $tern::<0xD2>(t1, t2, t3);
                $a[row + 2] = $tern::<0xD2>(t2, t3, t4);
                $a[row + 3] = $tern::<0xD2>(t3, t4, t0);
                $a[row + 4] = $tern::<0xD2>(t4, t0, t1);
            }

            // Iota
            $a[0] = $xor($a[0], $set1(rc as i64));
        }
    }};
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn keccak_f1600_8x_avx512(a: &mut [core::arch::x86_64::__m512i; 25]) {
    use core::arch::x86_64::{
        _mm512_rol_epi64, _mm512_set1_epi64, _mm512_ternarylogic_epi64, _mm512_xor_si512,
    };
    keccak_f1600_avx512_body!(
        a,
        _mm512_xor_si512,
        _mm512_ternarylogic_epi64,
        _mm512_rol_epi64,
        _mm512_set1_epi64
    );
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512vl")]
unsafe fn keccak_f1600_4x_avx512vl(a: &mut [core::arch::x86_64::__m256i; 25]) {
    use core::arch::x86_64::{
        _mm256_rol_epi64, _mm256_set1_epi64x, _mm256_ternarylogic_epi64, _mm256_xor_si256,
    };
    keccak_f1600_avx512_body!(
        a,
        _mm256_xor_si256,
        _mm256_ternarylogic_epi64,
        _mm256_rol_epi64,
        _mm256_set1_epi64x
    );
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn keccak_f1600_4x_avx2(a: &mut [core::arch::x86_64::__m256i; 25]) {
    use core::arch::x86_64::{
        _mm256_andnot_si256, _mm256_or_si256, _mm256_set1_epi64x, _mm256_slli_epi64,
        _mm256_srli_epi64, _mm256_xor_si256,
    };

    macro_rules! rol {
        ($r:literal, $x:expr) => {
            _mm256_or_si256(_mm256_slli_epi64::<$r>($x), _mm256_srli_epi64::<{ 64 - $r }>($x))
        };
    }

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

        let d0 = _mm256_xor_si256(c4, rol!(1, c1));
        let d1 = _mm256_xor_si256(c0, rol!(1, c2));
        let d2 = _mm256_xor_si256(c1, rol!(1, c3));
        let d3 = _mm256_xor_si256(c2, rol!(1, c4));
        let d4 = _mm256_xor_si256(c3, rol!(1, c0));

        for y in (0..25).step_by(5) {
            a[y] = _mm256_xor_si256(a[y], d0);
            a[y + 1] = _mm256_xor_si256(a[y + 1], d1);
            a[y + 2] = _mm256_xor_si256(a[y + 2], d2);
            a[y + 3] = _mm256_xor_si256(a[y + 3], d3);
            a[y + 4] = _mm256_xor_si256(a[y + 4], d4);
        }

        let mut cur = a[1];
        let mut next = a[10];
        a[10] = rol!(1, cur);
        cur = next;
        next = a[7];
        a[7] = rol!(3, cur);
        cur = next;
        next = a[11];
        a[11] = rol!(6, cur);
        cur = next;
        next = a[17];
        a[17] = rol!(10, cur);
        cur = next;
        next = a[18];
        a[18] = rol!(15, cur);
        cur = next;
        next = a[3];
        a[3] = rol!(21, cur);
        cur = next;
        next = a[5];
        a[5] = rol!(28, cur);
        cur = next;
        next = a[16];
        a[16] = rol!(36, cur);
        cur = next;
        next = a[8];
        a[8] = rol!(45, cur);
        cur = next;
        next = a[21];
        a[21] = rol!(55, cur);
        cur = next;
        next = a[24];
        a[24] = rol!(2, cur);
        cur = next;
        next = a[4];
        a[4] = rol!(14, cur);
        cur = next;
        next = a[15];
        a[15] = rol!(27, cur);
        cur = next;
        next = a[23];
        a[23] = rol!(41, cur);
        cur = next;
        next = a[19];
        a[19] = rol!(56, cur);
        cur = next;
        next = a[13];
        a[13] = rol!(8, cur);
        cur = next;
        next = a[12];
        a[12] = rol!(25, cur);
        cur = next;
        next = a[2];
        a[2] = rol!(43, cur);
        cur = next;
        next = a[20];
        a[20] = rol!(62, cur);
        cur = next;
        next = a[14];
        a[14] = rol!(18, cur);
        cur = next;
        next = a[22];
        a[22] = rol!(39, cur);
        cur = next;
        next = a[9];
        a[9] = rol!(61, cur);
        cur = next;
        next = a[6];
        a[6] = rol!(20, cur);
        cur = next;
        a[1] = rol!(44, cur);

        for row in (0..25).step_by(5) {
            let t0 = a[row];
            let t1 = a[row + 1];
            let t2 = a[row + 2];
            let t3 = a[row + 3];
            let t4 = a[row + 4];
            a[row] = _mm256_xor_si256(t0, _mm256_andnot_si256(t1, t2));
            a[row + 1] = _mm256_xor_si256(t1, _mm256_andnot_si256(t2, t3));
            a[row + 2] = _mm256_xor_si256(t2, _mm256_andnot_si256(t3, t4));
            a[row + 3] = _mm256_xor_si256(t3, _mm256_andnot_si256(t4, t0));
            a[row + 4] = _mm256_xor_si256(t4, _mm256_andnot_si256(t0, t1));
        }

        a[0] = _mm256_xor_si256(a[0], _mm256_set1_epi64x(rc as i64));
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[inline]
unsafe fn store_digests_8x(
    a: &[core::arch::x86_64::__m512i; 25],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::_mm512_storeu_si512;
    let mut w0 = [0u64; 8];
    let mut w1 = [0u64; 8];
    let mut w2 = [0u64; 8];
    let mut w3 = [0u64; 8];
    _mm512_storeu_si512(w0.as_mut_ptr().cast(), a[0]);
    _mm512_storeu_si512(w1.as_mut_ptr().cast(), a[1]);
    _mm512_storeu_si512(w2.as_mut_ptr().cast(), a[2]);
    _mm512_storeu_si512(w3.as_mut_ptr().cast(), a[3]);
    for (lane, &idx) in indices.iter().enumerate() {
        let digest = [w0[lane], w1[lane], w2[lane], w3[lane]];
        core::ptr::copy_nonoverlapping(digest.as_ptr().cast::<u8>(), out[idx].as_mut_ptr(), 32);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn store_digests_4x(
    a: &[core::arch::x86_64::__m256i; 25],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::_mm256_storeu_si256;
    let mut w0 = [0u64; 4];
    let mut w1 = [0u64; 4];
    let mut w2 = [0u64; 4];
    let mut w3 = [0u64; 4];
    _mm256_storeu_si256(w0.as_mut_ptr().cast(), a[0]);
    _mm256_storeu_si256(w1.as_mut_ptr().cast(), a[1]);
    _mm256_storeu_si256(w2.as_mut_ptr().cast(), a[2]);
    _mm256_storeu_si256(w3.as_mut_ptr().cast(), a[3]);
    for (lane, &idx) in indices.iter().enumerate() {
        let digest = [w0[lane], w1[lane], w2[lane], w3[lane]];
        core::ptr::copy_nonoverlapping(digest.as_ptr().cast::<u8>(), out[idx].as_mut_ptr(), 32);
    }
}

/// Absorbs a single padded final block (< 136 bytes) for lane `lane` directly into transposed
/// `lanes` (17 words x N lanes), avoiding stack-to-SIMD transpose shuffles.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn absorb_final_into<const N: usize>(msg: &[u8], lane: usize, out: &mut [[u64; N]; 17]) {
    let len = msg.len();
    debug_assert!(len < RATE);
    let full_words = len >> 3;
    let ptr = msg.as_ptr();
    // SAFETY: `full_words * 8 <= len`, so every unaligned u64 read is within `msg`.
    unsafe {
        for (w, word) in out.iter_mut().enumerate().take(full_words) {
            word[lane] = (ptr.add(w << 3) as *const u64).read_unaligned().to_le();
        }
        let rem = len & 7;
        let mut tail = 0u64;
        let tail_ptr = (&raw mut tail).cast::<u8>();
        if rem > 0 {
            core::ptr::copy_nonoverlapping(ptr.add(full_words << 3), tail_ptr, rem);
        }
        *tail_ptr.add(rem) = 0x01;
        out[full_words][lane] = tail.to_le();
    }
    out[16][lane] |= 0x8000_0000_0000_0000u64;
}

/// Absorbs one full 136-byte block for lane `lane` directly into transposed `out`.
#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn absorb_full_into<const N: usize>(msg: &[u8], lane: usize, out: &mut [[u64; N]; 17]) {
    debug_assert!(msg.len() >= RATE);
    let ptr = msg.as_ptr();
    // SAFETY: `msg.len() >= 136 = 17 * 8`.
    unsafe {
        for (w, word) in out.iter_mut().enumerate() {
            word[lane] = (ptr.add(w << 3) as *const u64).read_unaligned().to_le();
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn keccak256_1block_8x_avx512(
    buf: &[u8],
    ranges: &[(usize, usize)],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::{_mm512_loadu_si512, _mm512_set1_epi64, _mm512_setzero_si512};
    let mut transposed = [[0u64; 8]; 17];
    let mut max_len = 0usize;
    for (lane, &idx) in indices.iter().enumerate() {
        let (start, len) = ranges[idx];
        max_len = max_len.max(len);
        absorb_final_into(&buf[start..start + len], lane, &mut transposed);
    }
    let active_words = (max_len >> 3) + 1;
    let mut state = [_mm512_setzero_si512(); 25];
    for w in 0..active_words.min(17) {
        state[w] = _mm512_loadu_si512(transposed[w].as_ptr().cast());
    }
    if active_words < 17 {
        state[16] = _mm512_set1_epi64(i64::MIN);
    }
    keccak_f1600_8x_avx512(&mut state);
    store_digests_8x(&state, indices, out);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512vl")]
unsafe fn keccak256_1block_4x_avx512vl(
    buf: &[u8],
    ranges: &[(usize, usize)],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::{_mm256_loadu_si256, _mm256_set1_epi64x, _mm256_setzero_si256};
    let mut transposed = [[0u64; 4]; 17];
    let mut max_len = 0usize;
    for (lane, &idx) in indices.iter().enumerate() {
        let (start, len) = ranges[idx];
        max_len = max_len.max(len);
        absorb_final_into(&buf[start..start + len], lane, &mut transposed);
    }
    let active_words = (max_len >> 3) + 1;
    let mut state = [_mm256_setzero_si256(); 25];
    for w in 0..active_words.min(17) {
        state[w] = _mm256_loadu_si256(transposed[w].as_ptr().cast());
    }
    if active_words < 17 {
        state[16] = _mm256_set1_epi64x(i64::MIN);
    }
    keccak_f1600_4x_avx512vl(&mut state);
    store_digests_4x(&state, indices, out);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn keccak256_1block_4x_avx2(
    buf: &[u8],
    ranges: &[(usize, usize)],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::{_mm256_loadu_si256, _mm256_set1_epi64x, _mm256_setzero_si256};
    let mut transposed = [[0u64; 4]; 17];
    let mut max_len = 0usize;
    for (lane, &idx) in indices.iter().enumerate() {
        let (start, len) = ranges[idx];
        max_len = max_len.max(len);
        absorb_final_into(&buf[start..start + len], lane, &mut transposed);
    }
    let active_words = (max_len >> 3) + 1;
    let mut state = [_mm256_setzero_si256(); 25];
    for w in 0..active_words.min(17) {
        state[w] = _mm256_loadu_si256(transposed[w].as_ptr().cast());
    }
    if active_words < 17 {
        state[16] = _mm256_set1_epi64x(i64::MIN);
    }
    keccak_f1600_4x_avx2(&mut state);
    store_digests_4x(&state, indices, out);
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn keccak256_multi_8x_avx512(
    buf: &[u8],
    ranges: &[(usize, usize)],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::{
        _mm512_loadu_si512, _mm512_setzero_si512, _mm512_storeu_si512, _mm512_xor_si512,
    };
    let mut lane_blocks = [0usize; 8];
    let mut max_blocks = 0usize;
    for (lane, &idx) in indices.iter().enumerate() {
        let b = ranges[idx].1 / RATE + 1;
        lane_blocks[lane] = b;
        max_blocks = max_blocks.max(b);
    }

    let mut state = [_mm512_setzero_si512(); 25];
    for blk in 0..max_blocks {
        let byte_off = blk * RATE;
        let mut transposed = [[0u64; 8]; 17];
        for (lane, &idx) in indices.iter().enumerate() {
            if blk < lane_blocks[lane] {
                let (start, len) = ranges[idx];
                let rem = len.saturating_sub(byte_off);
                if rem >= RATE {
                    absorb_full_into(
                        &buf[start + byte_off..start + byte_off + RATE],
                        lane,
                        &mut transposed,
                    );
                } else {
                    absorb_final_into(&buf[start + byte_off..start + len], lane, &mut transposed);
                }
            }
        }
        for w in 0..17 {
            state[w] =
                _mm512_xor_si512(state[w], _mm512_loadu_si512(transposed[w].as_ptr().cast()));
        }
        keccak_f1600_8x_avx512(&mut state);

        let any_finished = lane_blocks[..indices.len()].iter().any(|&b| blk + 1 == b);
        if any_finished {
            let mut w0 = [0u64; 8];
            let mut w1 = [0u64; 8];
            let mut w2 = [0u64; 8];
            let mut w3 = [0u64; 8];
            _mm512_storeu_si512(w0.as_mut_ptr().cast(), state[0]);
            _mm512_storeu_si512(w1.as_mut_ptr().cast(), state[1]);
            _mm512_storeu_si512(w2.as_mut_ptr().cast(), state[2]);
            _mm512_storeu_si512(w3.as_mut_ptr().cast(), state[3]);
            for (lane, &idx) in indices.iter().enumerate() {
                if blk + 1 == lane_blocks[lane] {
                    let digest = [w0[lane], w1[lane], w2[lane], w3[lane]];
                    core::ptr::copy_nonoverlapping(
                        digest.as_ptr().cast::<u8>(),
                        out[idx].as_mut_ptr(),
                        32,
                    );
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512vl")]
unsafe fn keccak256_multi_4x_avx512vl(
    buf: &[u8],
    ranges: &[(usize, usize)],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::{
        _mm256_loadu_si256, _mm256_setzero_si256, _mm256_storeu_si256, _mm256_xor_si256,
    };
    let mut lane_blocks = [0usize; 4];
    let mut max_blocks = 0usize;
    for (lane, &idx) in indices.iter().enumerate() {
        let b = ranges[idx].1 / RATE + 1;
        lane_blocks[lane] = b;
        max_blocks = max_blocks.max(b);
    }

    let mut state = [_mm256_setzero_si256(); 25];
    for blk in 0..max_blocks {
        let byte_off = blk * RATE;
        let mut transposed = [[0u64; 4]; 17];
        for (lane, &idx) in indices.iter().enumerate() {
            if blk < lane_blocks[lane] {
                let (start, len) = ranges[idx];
                let rem = len.saturating_sub(byte_off);
                if rem >= RATE {
                    absorb_full_into(
                        &buf[start + byte_off..start + byte_off + RATE],
                        lane,
                        &mut transposed,
                    );
                } else {
                    absorb_final_into(&buf[start + byte_off..start + len], lane, &mut transposed);
                }
            }
        }
        for w in 0..17 {
            state[w] =
                _mm256_xor_si256(state[w], _mm256_loadu_si256(transposed[w].as_ptr().cast()));
        }
        keccak_f1600_4x_avx512vl(&mut state);

        let any_finished = lane_blocks[..indices.len()].iter().any(|&b| blk + 1 == b);
        if any_finished {
            let mut w0 = [0u64; 4];
            let mut w1 = [0u64; 4];
            let mut w2 = [0u64; 4];
            let mut w3 = [0u64; 4];
            _mm256_storeu_si256(w0.as_mut_ptr().cast(), state[0]);
            _mm256_storeu_si256(w1.as_mut_ptr().cast(), state[1]);
            _mm256_storeu_si256(w2.as_mut_ptr().cast(), state[2]);
            _mm256_storeu_si256(w3.as_mut_ptr().cast(), state[3]);
            for (lane, &idx) in indices.iter().enumerate() {
                if blk + 1 == lane_blocks[lane] {
                    let digest = [w0[lane], w1[lane], w2[lane], w3[lane]];
                    core::ptr::copy_nonoverlapping(
                        digest.as_ptr().cast::<u8>(),
                        out[idx].as_mut_ptr(),
                        32,
                    );
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn keccak256_multi_4x_avx2(
    buf: &[u8],
    ranges: &[(usize, usize)],
    indices: &[usize],
    out: &mut [B256],
) {
    use core::arch::x86_64::{
        _mm256_loadu_si256, _mm256_setzero_si256, _mm256_storeu_si256, _mm256_xor_si256,
    };
    let mut lane_blocks = [0usize; 4];
    let mut max_blocks = 0usize;
    for (lane, &idx) in indices.iter().enumerate() {
        let b = ranges[idx].1 / RATE + 1;
        lane_blocks[lane] = b;
        max_blocks = max_blocks.max(b);
    }

    let mut state = [_mm256_setzero_si256(); 25];
    for blk in 0..max_blocks {
        let byte_off = blk * RATE;
        let mut transposed = [[0u64; 4]; 17];
        for (lane, &idx) in indices.iter().enumerate() {
            if blk < lane_blocks[lane] {
                let (start, len) = ranges[idx];
                let rem = len.saturating_sub(byte_off);
                if rem >= RATE {
                    absorb_full_into(
                        &buf[start + byte_off..start + byte_off + RATE],
                        lane,
                        &mut transposed,
                    );
                } else {
                    absorb_final_into(&buf[start + byte_off..start + len], lane, &mut transposed);
                }
            }
        }
        for w in 0..17 {
            state[w] =
                _mm256_xor_si256(state[w], _mm256_loadu_si256(transposed[w].as_ptr().cast()));
        }
        keccak_f1600_4x_avx2(&mut state);

        let any_finished = lane_blocks[..indices.len()].iter().any(|&b| blk + 1 == b);
        if any_finished {
            let mut w0 = [0u64; 4];
            let mut w1 = [0u64; 4];
            let mut w2 = [0u64; 4];
            let mut w3 = [0u64; 4];
            _mm256_storeu_si256(w0.as_mut_ptr().cast(), state[0]);
            _mm256_storeu_si256(w1.as_mut_ptr().cast(), state[1]);
            _mm256_storeu_si256(w2.as_mut_ptr().cast(), state[2]);
            _mm256_storeu_si256(w3.as_mut_ptr().cast(), state[3]);
            for (lane, &idx) in indices.iter().enumerate() {
                if blk + 1 == lane_blocks[lane] {
                    let digest = [w0[lane], w1[lane], w2[lane], w3[lane]];
                    core::ptr::copy_nonoverlapping(
                        digest.as_ptr().cast::<u8>(),
                        out[idx].as_mut_ptr(),
                        32,
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_keccak_matches_scalar_across_lengths_and_batch_sizes() {
        let lens = [0, 1, 7, 8, 31, 32, 33, 63, 64, 134, 135, 136, 137, 271, 272, 273, 408, 532];
        let mut buf = Vec::new();
        let mut all_ranges = Vec::new();
        for (i, &len) in lens.iter().enumerate() {
            let start = buf.len();
            for j in 0..len {
                buf.push(((i * 31 + j * 17 + 5) & 0xff) as u8);
            }
            all_ranges.push((start, len));
        }

        for batch_size in 1..=16 {
            for start_idx in 0..all_ranges.len() {
                let mut ranges = Vec::with_capacity(batch_size);
                for k in 0..batch_size {
                    ranges.push(all_ranges[(start_idx + k) % all_ranges.len()]);
                }
                let mut got = vec![B256::ZERO; batch_size];
                batch_keccak256_ranges(&buf, &ranges, &mut got);
                for (k, &(s, l)) in ranges.iter().enumerate() {
                    assert_eq!(
                        got[k],
                        keccak256(&buf[s..s + l]),
                        "batch={batch_size} k={k} len={l}"
                    );
                }
            }
        }
    }
}
