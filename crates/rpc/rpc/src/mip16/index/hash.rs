//! Keyed wyhash64 and domain-tagged 42-bit index key hashing (`HIST0003`).

pub const DEFAULT_SEED: u64 = 0x9e37_79b9_7f4a_7c15;
pub const H42_MASK: u64 = (1u64 << 42) - 1;

pub const TAG_LOG_ADDR: u8 = 0x01;
pub const TAG_LOG_T0: u8 = 0x02;
pub const TAG_LOG_T1: u8 = 0x03;
pub const TAG_LOG_T2: u8 = 0x04;
pub const TAG_LOG_T3: u8 = 0x05;
pub const TAG_LOG_ADDR_T0: u8 = 0x06;
pub const TAG_LOG_T0_T1: u8 = 0x07;
pub const TAG_LOG_T0_T2: u8 = 0x08;
pub const TAG_LOG_TOPIC_ANY: u8 = 0x09;
pub const TAG_TX_FROM: u8 = 0x10;
pub const TAG_TX_TO: u8 = 0x11;
pub const TAG_TX_TO_SEL: u8 = 0x12;
pub const TAG_TX_ETH_OUT: u8 = 0x13;
pub const TAG_TX_ETH_IN: u8 = 0x14;
pub const TAG_TRACE_FROM: u8 = 0x20;
pub const TAG_TRACE_TO: u8 = 0x21;
pub const TAG_TRACE_TO_SEL: u8 = 0x22;
pub const TAG_ETH_OUT: u8 = 0x23;
pub const TAG_ETH_IN: u8 = 0x24;
pub const TAG_INT_ETH_OUT: u8 = 0x25;
pub const TAG_INT_ETH_IN: u8 = 0x26;

const S0: u64 = 0xa076_1d64_78bd_642f;
const S1: u64 = 0xe703_7ed1_a0b4_28db;
const S2: u64 = 0x8ebc_6af0_9c88_c6e3;
const S3: u64 = 0x5899_65cc_7537_4cc3;

#[inline(always)]
fn wymix(a: u64, b: u64) -> u64 {
    let r = (a as u128).wrapping_mul(b as u128);
    (r as u64) ^ ((r >> 64) as u64)
}

#[inline(always)]
fn r4(p: &[u8]) -> u64 {
    u32::from_le_bytes(p[..4].try_into().unwrap()) as u64
}

#[inline(always)]
fn r8(p: &[u8]) -> u64 {
    u64::from_le_bytes(p[..8].try_into().unwrap())
}

#[inline]
pub fn wyhash64(data: &[u8], seed: u64) -> u64 {
    let len = data.len();
    let mut s = seed ^ wymix(seed ^ S0, S1);
    let (a, b): (u64, u64);
    if len <= 16 {
        if len >= 4 {
            a = (r4(data) << 32) | r4(&data[(len >> 3) << 2..]);
            b = (r4(&data[len - 4..]) << 32) | r4(&data[len - 4 - ((len >> 3) << 2)..]);
        } else if len > 0 {
            a = ((data[0] as u64) << 16) | ((data[len >> 1] as u64) << 8) | (data[len - 1] as u64);
            b = 0;
        } else {
            a = 0;
            b = 0;
        }
    } else {
        let mut i = len;
        let mut p = data;
        if i > 48 {
            let mut see1 = s;
            let mut see2 = s;
            loop {
                s = wymix(r8(p) ^ S1, r8(&p[8..]) ^ s);
                see1 = wymix(r8(&p[16..]) ^ S2, r8(&p[24..]) ^ see1);
                see2 = wymix(r8(&p[32..]) ^ S3, r8(&p[40..]) ^ see2);
                p = &p[48..];
                i -= 48;
                if i <= 48 {
                    break;
                }
            }
            s ^= see1 ^ see2;
        }
        while i > 16 {
            s = wymix(r8(p) ^ S1, r8(&p[8..]) ^ s);
            p = &p[16..];
            i -= 16;
        }
        a = r8(&data[len - 16..]);
        b = r8(&data[len - 8..]);
    }
    wymix(S1 ^ (len as u64), wymix(a ^ S1, b ^ s))
}

#[inline]
pub fn hash42(data: &[u8], seed: u64) -> u64 {
    wyhash64(data, seed) & H42_MASK
}

#[inline]
pub fn hash_tag_addr(tag: u8, addr: &[u8; 20]) -> u64 {
    let mut k = [0u8; 21];
    k[0] = tag;
    k[1..21].copy_from_slice(addr);
    hash42(&k, DEFAULT_SEED)
}

#[inline]
pub fn hash_tag_topic(pos: usize, topic: &[u8; 32]) -> u64 {
    let tag = match pos {
        0 => TAG_LOG_T0,
        1 => TAG_LOG_T1,
        2 => TAG_LOG_T2,
        _ => TAG_LOG_T3,
    };
    let mut k = [0u8; 33];
    k[0] = tag;
    k[1..33].copy_from_slice(topic);
    hash42(&k, DEFAULT_SEED)
}

#[inline]
pub fn hash_tag_topic_any(topic: &[u8; 32]) -> u64 {
    let mut k = [0u8; 33];
    k[0] = TAG_LOG_TOPIC_ANY;
    k[1..33].copy_from_slice(topic);
    hash42(&k, DEFAULT_SEED)
}

#[inline]
pub fn hash_tag_addr_t0(addr: &[u8; 20], t0: &[u8; 32]) -> u64 {
    let mut k = [0u8; 53];
    k[0] = TAG_LOG_ADDR_T0;
    k[1..21].copy_from_slice(addr);
    k[21..53].copy_from_slice(t0);
    hash42(&k, DEFAULT_SEED)
}

#[inline]
pub fn hash_tag_t0_ti(tag: u8, t0: &[u8; 32], ti: &[u8; 32]) -> u64 {
    let mut k = [0u8; 65];
    k[0] = tag;
    k[1..33].copy_from_slice(t0);
    k[33..65].copy_from_slice(ti);
    hash42(&k, DEFAULT_SEED)
}

#[inline]
pub fn hash_tag_addr_sel(tag: u8, addr: &[u8; 20], sel: &[u8; 4]) -> u64 {
    let mut k = [0u8; 25];
    k[0] = tag;
    k[1..21].copy_from_slice(addr);
    k[21..25].copy_from_slice(sel);
    hash42(&k, DEFAULT_SEED)
}
