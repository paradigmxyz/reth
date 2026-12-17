use crate::{Address, B256};

/// Software fallback table for CRC32C (Castagnoli polynomial 0x82F63B78).
const CRC32C_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0usize;
        while j < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0x82F6_3B78;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute CRC32C checksum over `data`, using hardware SSE4.2 instructions when available.
#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

/// Update an existing CRC32C checksum with additional `data`.
#[inline]
pub fn crc32c_update(init: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse4.2") {
            // SAFETY: SSE4.2 was verified at runtime.
            return unsafe { crc32c_sse42(init, data) };
        }
    }
    crc32c_sw(init, data)
}

#[inline]
fn crc32c_sw(init: u32, data: &[u8]) -> u32 {
    let mut crc = !init;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xff) as usize;
        crc = (crc >> 8) ^ CRC32C_TABLE[idx];
    }
    !crc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(init: u32, data: &[u8]) -> u32 {
    use core::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut crc = (!init) as u64;
    let (chunks, rem) = data.as_chunks::<8>();
    for &chunk in chunks {
        let v = u64::from_le_bytes(chunk);
        crc = _mm_crc32_u64(crc, v);
    }
    let mut crc32 = crc as u32;
    for &b in rem {
        crc32 = _mm_crc32_u8(crc32, b);
    }
    !crc32
}

/// Non-cryptographic 64-bit mixing hash (wyhash/splitmix-style) for hot-tier raw-key probing.
#[inline]
pub(crate) const fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
pub fn fast_hash64(bytes: &[u8]) -> u64 {
    let mut h = 0x517c_c1b7_2722_0a95 ^ (bytes.len() as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let w = u64::from_le_bytes(chunk);
        h = mix64(h ^ w);
    }
    if !rem.is_empty() {
        let mut tail = 0u64;
        for (i, &b) in rem.iter().enumerate() {
            tail |= (b as u64) << (i * 8);
        }
        h = mix64(h ^ tail);
    }
    mix64(h)
}

#[inline]
pub fn fast_hash_b256(k: &B256) -> u64 {
    fast_hash64(&k.0)
}

#[inline]
pub fn fast_hash_addr(a: &Address) -> u64 {
    fast_hash64(&a.0)
}

#[inline]
pub fn fast_hash_slot(a: &Address, slot: &B256) -> u64 {
    let mut key = [0; 52];
    key[..20].copy_from_slice(&a.0);
    key[20..].copy_from_slice(&slot.0);
    fast_hash64(&key)
}

/// Seeded XXH64 for compact tags, independent of the SplitMix-based lookup
/// hashes. The salt selects a hash family, not a cryptographic secret.
#[inline]
pub fn keyed_hash64(data: &[u8], salt: u64) -> u64 {
    const P1: u64 = 0x9e37_79b1_85eb_ca87;
    const P2: u64 = 0xc2b2_ae3d_27d4_eb4f;
    const P3: u64 = 0x1656_67b1_9e37_79f9;
    const P4: u64 = 0x85eb_ca77_c2b2_ae63;
    const P5: u64 = 0x27d4_eb2f_1656_67c5;

    #[inline]
    fn round(acc: u64, word: u64) -> u64 {
        acc.wrapping_add(word.wrapping_mul(P2))
            .rotate_left(31)
            .wrapping_mul(P1)
    }

    let (stripes, tail) = data.as_chunks::<32>();
    let mut hash = if stripes.is_empty() {
        salt.wrapping_add(P5)
    } else {
        let mut lanes = [
            salt.wrapping_add(P1).wrapping_add(P2),
            salt.wrapping_add(P2),
            salt,
            salt.wrapping_sub(P1),
        ];
        for stripe in stripes {
            for (lane, word) in lanes.iter_mut().zip(stripe.as_chunks::<8>().0) {
                *lane = round(*lane, u64::from_le_bytes(*word));
            }
        }
        let mut sum = lanes[0]
            .rotate_left(1)
            .wrapping_add(lanes[1].rotate_left(7))
            .wrapping_add(lanes[2].rotate_left(12))
            .wrapping_add(lanes[3].rotate_left(18));
        for lane in lanes {
            sum = (sum ^ round(0, lane)).wrapping_mul(P1).wrapping_add(P4);
        }
        sum
    };
    hash = hash.wrapping_add(data.len() as u64);
    let (words, mut tail) = tail.as_chunks::<8>();
    for word in words {
        hash ^= round(0, u64::from_le_bytes(*word));
        hash = hash.rotate_left(27).wrapping_mul(P1).wrapping_add(P4);
    }
    if let Some((word, rest)) = tail.split_first_chunk::<4>() {
        hash ^= u64::from(u32::from_le_bytes(*word)).wrapping_mul(P1);
        hash = hash.rotate_left(23).wrapping_mul(P2).wrapping_add(P3);
        tail = rest;
    }
    for &byte in tail {
        hash ^= u64::from(byte).wrapping_mul(P5);
        hash = hash.rotate_left(11).wrapping_mul(P1);
    }
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(P2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(P3);
    hash ^ (hash >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyed_xxh64_vectors_and_avalanche() {
        let data: Vec<u8> = (0..=255).collect();
        // Reference XXH64, seed 42, including the 20/32/52-byte key paths.
        for (n, expected) in [
            (0, 0x98b1_582b_0977_e704),
            (1, 0x83a7_b47f_8d92_d727),
            (20, 0x3a71_53a4_7c5d_65b9),
            (32, 0x8809_e1ca_0be2_5072),
            (52, 0xbb05_2edb_edc9_d214),
            (79, 0xdb38_cd94_2166_e698),
            (255, 0xaeb5_4eaf_05b9_4876),
        ] {
            assert_eq!(keyed_hash64(&data[..n], 42), expected);
            assert_ne!(keyed_hash64(&data[..n], 43), expected);
        }
        let mut key = [0; 32];
        let base = keyed_hash64(&key, 42);
        let mut changed = 0;
        for bit in 0..256 {
            key[bit / 8] ^= 1 << (bit % 8);
            changed += (base ^ keyed_hash64(&key, 42)).count_ones();
            key[bit / 8] ^= 1 << (bit % 8);
        }
        assert!((30 * 256..=34 * 256).contains(&changed));
    }

    #[test]
    fn keyed_tags_do_not_track_lookup_bits() {
        let mut differences = [0u32; 64];
        let mut key = B256::default();
        for i in 0..16384u64 {
            key.0[24..].copy_from_slice(&i.to_be_bytes());
            let xor = keyed_hash64(&key.0, 42) ^ fast_hash_b256(&key);
            for (bit, count) in differences.iter_mut().enumerate() {
                *count += ((xor >> bit) & 1) as u32;
            }
        }
        for count in differences {
            assert!(count.abs_diff(8192) < 384);
        }
    }

    #[test]
    fn castagnoli_vectors_and_incremental_updates() {
        assert_eq!(crc32c(b""), 0);
        assert_eq!(crc32c(b"123456789"), 0xe306_9283);
        let data: Vec<u8> = (0..=255).collect();
        for i in 0..=data.len() {
            let left = crc32c(&data[..i]);
            assert_eq!(left, crc32c_sw(0, &data[..i]));
            assert_eq!(crc32c_update(left, &data[i..]), crc32c_sw(0, &data));
        }
    }

    #[test]
    fn slot_hash_uses_both_keys() {
        let a = Address([1; 20]);
        let slot = B256([2; 32]);
        let hash = fast_hash_slot(&a, &slot);
        assert_ne!(hash, fast_hash_slot(&Address::default(), &slot));
        assert_ne!(hash, fast_hash_slot(&a, &B256::default()));
        assert_eq!(
            hash,
            fast_hash64(&[a.0.as_slice(), slot.0.as_slice()].concat())
        );
    }
}
