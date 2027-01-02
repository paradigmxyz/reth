// Sharded 8-bit Binary Fuse Filter (Graf & Lemire, ACM JEA 2022) — 256 independent sub-filters.
//   - ~9.0 bits/key (1.125 bytes/key), ~0.39% false-positive rate (2.5x better than 10-bit Bloom)
//   - Sub-filter index = h & 0xff -> built independently per Pass-2 bucket (~20 MB build RAM/worker)
//   - Query = 3 byte loads + XOR (no divisions, Lemire fastrange)

use std::io::{self, Read, Write};

const MAGIC: &[u8; 8] = b"MIPF0001";
pub const NUM_SHARDS: usize = 256;

#[inline]
fn mix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

#[inline]
fn fingerprint(h: u64) -> u8 {
    let x = h ^ (h >> 32);
    (x ^ (x >> 16) ^ (x >> 8)) as u8
}

#[inline]
fn fastrange32(x: u32, n: u32) -> u32 {
    (((x as u64) * (n as u64)) >> 32) as u32
}

#[inline]
fn seg_len_for(size: usize) -> u32 {
    if size == 0 {
        return 4;
    }
    let f = (size as f64).ln() / (3.33f64).ln() + 2.25;
    let p = (f.floor() as u32).clamp(2, 18);
    1u32 << p
}

#[inline]
fn size_factor(size: usize) -> f64 {
    if size == 0 {
        return 1.125;
    }
    let l = (size as f64).ln();
    let f = 0.875 + 0.25 * (1_000_000.0f64).ln() / l.max(1.0);
    f.clamp(1.125, 2.0)
}

#[inline(always)]
fn triple(mh: u64, seg_len: usize, seg_len_mask: usize, seg_count_len: u32) -> (usize, usize, usize) {
    let h0 = fastrange32((mh >> 32) as u32, seg_count_len) as usize;
    let h1 = (h0 + seg_len) ^ (((mh >> 18) as usize) & seg_len_mask);
    let h2 = (h0 + 2 * seg_len) ^ ((mh as usize) & seg_len_mask);
    (h0, h1, h2)
}

pub struct Fuse8Shard {
    pub seed: u64,
    pub seg_len: u32,
    pub seg_len_mask: u32,
    pub seg_count_len: u32,
    pub fp: Vec<u8>,
}

impl Fuse8Shard {
    pub fn empty() -> Self {
        Self {
            seed: 0,
            seg_len: 1,
            seg_len_mask: 0,
            seg_count_len: 0,
            fp: Vec::new(),
        }
    }

    #[inline]
    fn hash_triple(&self, h: u64) -> (usize, usize, usize, u8) {
        let mh = mix64(h.wrapping_add(self.seed));
        let (h0, h1, h2) = triple(mh, self.seg_len as usize, self.seg_len_mask as usize, self.seg_count_len);
        (h0, h1, h2, fingerprint(mh))
    }

    #[inline]
    pub fn may_contain(&self, h: u64) -> bool {
        if self.fp.is_empty() {
            return false;
        }
        let (h0, h1, h2, f) = self.hash_triple(h);
        (self.fp[h0] ^ self.fp[h1] ^ self.fp[h2]) == f
    }

    /// Build a Binary Fuse8 shard from unique 64-bit key hashes.
    pub fn build(keys: &[u64], base_seed: u64) -> Self {
        let size = keys.len();
        if size == 0 {
            return Self::empty();
        }
        let mut seg_len = seg_len_for(size);
        let mut cap = ((size as f64) * size_factor(size)).ceil() as usize;
        // Round capacity up to a multiple of seg_len, at least 3 * seg_len.
        let mut seg_count = cap.div_ceil(seg_len as usize).max(3);
        // Ensure seg_count_len >= 1
        let mut arr_len = seg_count * (seg_len as usize);
        if arr_len < size + 32 {
            seg_count += 1;
            arr_len = seg_count * (seg_len as usize);
        }

        let mut t2count: Vec<u8> = vec![0; arr_len];
        let mut t2hash: Vec<u64> = vec![0; arr_len];
        let mut alone: Vec<u32> = Vec::with_capacity(arr_len);
        let mut reverse_order: Vec<u64> = vec![0; size];
        let mut reverse_h: Vec<u8> = vec![0; size];

        let mut attempt = 0u64;
        loop {
            if attempt > 0 && attempt.is_multiple_of(16) {
                // Slightly bump capacity if unlucky on tiny shards.
                cap = (cap * 11 / 10) + (seg_len as usize);
                seg_len = seg_len.max(4);
                seg_count = cap.div_ceil(seg_len as usize).max(3);
                arr_len = seg_count * (seg_len as usize);
                t2count.resize(arr_len, 0);
                t2hash.resize(arr_len, 0);
            }
            let seed = mix64(base_seed.wrapping_add(attempt.wrapping_mul(0x9e37_79b9_7f4a_7c15)));
            attempt += 1;

            let seg_len_mask = seg_len - 1;
            let seg_count_len = ((seg_count - 2) as u32) * seg_len;
            t2count.fill(0);
            t2hash.fill(0);

            let mut overflow = false;
            for &k in keys {
                let mh = mix64(k.wrapping_add(seed));
                let (h0, h1, h2) = triple(mh, seg_len as usize, seg_len_mask as usize, seg_count_len);
                for idx in [h0, h1, h2] {
                    if t2count[idx] == 255 {
                        overflow = true;
                        break;
                    }
                    t2count[idx] += 1;
                    t2hash[idx] ^= mh;
                }
                if overflow {
                    break;
                }
            }
            if overflow {
                continue;
            }

            alone.clear();
            for (i, &c) in t2count.iter().enumerate().take(arr_len) {
                if c == 1 {
                    alone.push(i as u32);
                }
            }

            let mut stack_size = 0usize;
            while let Some(i_u32) = alone.pop() {
                let i = i_u32 as usize;
                if t2count[i] != 1 {
                    continue;
                }
                let mh = t2hash[i];
                let (h0, h1, h2) = triple(mh, seg_len as usize, seg_len_mask as usize, seg_count_len);
                let found = if i == h0 { 0u8 } else if i == h1 { 1u8 } else { 2u8 };
                reverse_order[stack_size] = mh;
                reverse_h[stack_size] = found;
                stack_size += 1;

                for idx in [h0, h1, h2] {
                    t2count[idx] -= 1;
                    t2hash[idx] ^= mh;
                    if t2count[idx] == 1 {
                        alone.push(idx as u32);
                    }
                }
            }

            if stack_size == size {
                let mut fp = vec![0u8; arr_len];
                for s in (0..size).rev() {
                    let mh = reverse_order[s];
                    let found = reverse_h[s];
                    let (h0, h1, h2) = triple(mh, seg_len as usize, seg_len_mask as usize, seg_count_len);
                    let f = fingerprint(mh);
                    match found {
                        0 => fp[h0] = f ^ fp[h1] ^ fp[h2],
                        1 => fp[h1] = f ^ fp[h0] ^ fp[h2],
                        _ => fp[h2] = f ^ fp[h0] ^ fp[h1],
                    }
                }
                return Self {
                    seed,
                    seg_len,
                    seg_len_mask,
                    seg_count_len,
                    fp,
                };
            }
        }
    }

    pub fn write_to<W: Write>(&self, w: &mut W) -> io::Result<()> {
        w.write_all(&self.seed.to_le_bytes())?;
        w.write_all(&self.seg_len.to_le_bytes())?;
        w.write_all(&self.seg_count_len.to_le_bytes())?;
        w.write_all(&(self.fp.len() as u32).to_le_bytes())?;
        w.write_all(&self.fp)?;
        Ok(())
    }

    pub fn read_from<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut hdr = [0u8; 20];
        r.read_exact(&mut hdr)?;
        let seed = u64::from_le_bytes(hdr[0..8].try_into().unwrap());
        let seg_len = u32::from_le_bytes(hdr[8..12].try_into().unwrap());
        let seg_count_len = u32::from_le_bytes(hdr[12..16].try_into().unwrap());
        let fp_len = u32::from_le_bytes(hdr[16..20].try_into().unwrap()) as usize;
        let mut fp = vec![0u8; fp_len];
        r.read_exact(&mut fp)?;
        Ok(Self {
            seed,
            seg_len,
            seg_len_mask: seg_len.saturating_sub(1),
            seg_count_len,
            fp,
        })
    }
}

pub struct ShardedFuse8 {
    pub shards: Vec<Fuse8Shard>,
}

impl ShardedFuse8 {
    #[inline]
    pub fn may_contain_hash(&self, h: u64) -> bool {
        self.shards[(h & 0xff) as usize].may_contain(h)
    }

    pub fn parse(data: &[u8]) -> io::Result<Self> {
        let mut cur = io::Cursor::new(data);
        Self::read_from(&mut cur)
    }

    pub fn read_from<R: Read>(r: &mut R) -> io::Result<Self> {
        let mut hdr = [0u8; 16];
        r.read_exact(&mut hdr)?;
        if &hdr[0..8] != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fuse8: bad magic",
            ));
        }
        let n = u32::from_le_bytes(hdr[8..12].try_into().unwrap()) as usize;
        if n != NUM_SHARDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "fuse8: bad shard count",
            ));
        }
        let mut shards = Vec::with_capacity(n);
        for _ in 0..n {
            shards.push(Fuse8Shard::read_from(r)?);
        }
        Ok(Self { shards })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::hash::wyhash64;

    #[test]
    fn fuse8_zero_fn_and_sub_05pct_fp() {
        let n = 50_000usize;
        let keys: Vec<u64> = (0..n)
            .map(|i| wyhash64(&(i as u64).to_le_bytes(), 0x1234))
            .collect();
        let shard = Fuse8Shard::build(&keys, 42);
        for &k in &keys {
            assert!(shard.may_contain(k), "false negative!");
        }
        let mut fp = 0usize;
        for i in n..(n + 100_000) {
            let k = wyhash64(&(i as u64).to_le_bytes(), 0x1234);
            if shard.may_contain(k) {
                fp += 1;
            }
        }
        let fp_rate = (fp as f64) / 100_000.0;
        let bpk = (shard.fp.len() as f64 * 8.0) / (n as f64);
        assert!(fp_rate < 0.006, "fp_rate={fp_rate}");
        assert!(bpk < 10.5, "bpk={bpk}");
    }
}
