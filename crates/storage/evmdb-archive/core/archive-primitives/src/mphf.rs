//! Partitioned bucket-and-pilot minimal perfect hashing. Only keys supplied to
//! build have a defined index; an MPHF is not a membership test.
use crate::{Error, Result, WorkerPool, checksum::mix64, wire};
use std::sync::OnceLock;

const MAGIC: &[u8; 4] = b"PTH1";
const BAD: Error = Error::Corrupt("invalid MPHF partition");
const PART_SIZE: usize = 4096;
const GROUP: usize = 32;
const ESC: u8 = 255;

#[derive(Debug, Clone)]
pub struct PthashMphf {
    len: usize,
    parts: Box<[Partition]>,
}

#[derive(Debug, Clone)]
struct Partition {
    base: usize,
    len: usize,
    seed: u64,
    pilots: Box<[u8]>,
    ranks: Box<[u32]>,
    escapes: Box<[u16]>,
}

#[inline]
fn reduce(h: u64, n: usize) -> usize {
    ((u128::from(h) * n as u128) >> 64) as usize
}

#[inline]
fn bucket(hash: u64, buckets: usize) -> usize {
    // Skew towards a few large buckets, leaving many small buckets for
    // the end of the build where only a handful of holes remain.
    let x = hash >> 32;
    let square = (x * x) >> 32;
    let cube = (square * x) >> 32;
    let skew = (x + 5 * square + 4 * cube) / 10;
    ((skew * buckets as u64) >> 32) as usize
}

#[inline]
fn pilot_hash(p: u16) -> u64 {
    u64::from(p).wrapping_mul(0x9e37_79b9_7f4a_7c15)
}

#[inline]
fn slot(hash: u64, pilot: u64, len: usize) -> usize {
    reduce((hash ^ pilot).wrapping_mul(0xd6e8_feb8_6659_fd93), len)
}

fn buckets(n: usize) -> usize {
    (2 * n as u64).div_ceil(7) as usize
}

impl Partition {
    fn build(keys: &[u64], base: usize) -> Result<Self> {
        let len = keys.len();
        for attempt in 1..=64 {
            let seed = mix64(attempt);
            if let Some(full) = place(keys, seed) {
                let mut pilots = Vec::with_capacity(full.len());
                let mut escapes = Vec::new();
                for p in full {
                    if p >= u16::from(ESC) {
                        pilots.push(ESC);
                        escapes.push(p);
                    } else {
                        pilots.push(p as u8);
                    }
                }
                return Self::new(
                    base,
                    len,
                    seed,
                    pilots.into_boxed_slice(),
                    escapes.into_boxed_slice(),
                );
            }
            if attempt == 1 {
                let mut sorted = keys.to_vec();
                sorted.sort_unstable();
                if sorted.windows(2).any(|w| w[0] == w[1]) {
                    return Err(Error::InvalidInput("duplicate MPHF key"));
                }
            }
        }
        Err(Error::InvalidInput("MPHF pilot search exhausted"))
    }

    fn new(
        base: usize,
        len: usize,
        seed: u64,
        pilots: Box<[u8]>,
        escapes: Box<[u16]>,
    ) -> Result<Self> {
        let mut count = 0;
        let ranks = pilots
            .chunks(GROUP)
            .map(|chunk| {
                let start = count;
                count += chunk.iter().filter(|&&p| p == ESC).count();
                start as u32
            })
            .collect();
        if count != escapes.len() {
            return Err(BAD);
        }
        Ok(Self {
            base,
            len,
            seed,
            pilots,
            ranks,
            escapes,
        })
    }

    #[inline]
    fn index(&self, h: u64) -> usize {
        if self.len == 0 {
            return 0;
        }
        let hash = mix64(h.wrapping_add(self.seed));
        let b = bucket(hash, self.pilots.len());
        let p = self.pilots[b];
        let pilot = if p == ESC {
            let rank = self.ranks[b / GROUP] as usize
                + self.pilots[b / GROUP * GROUP..b]
                    .iter()
                    .filter(|&&x| x == ESC)
                    .count();
            self.escapes[rank]
        } else {
            u16::from(p)
        };
        self.base + slot(hash, pilot_hash(pilot), self.len)
    }
}

// Counting-sort hashes into contiguous buckets, then visit in descending
// cardinality. Only the candidate slots of a successful pilot are committed.
fn place(keys: &[u64], seed: u64) -> Option<Vec<u16>> {
    let len = keys.len();
    let m = buckets(len);
    let mut starts = vec![0usize; m + 1];
    for &h in keys {
        starts[bucket(mix64(h.wrapping_add(seed)), m)] += 1;
    }
    let mut end = 0;
    for n in &mut starts {
        end += *n;
        *n = end;
    }
    let mut hashes = vec![0u64; len];
    for &h in keys {
        let hash = mix64(h.wrapping_add(seed));
        let b = bucket(hash, m);
        starts[b] -= 1;
        hashes[starts[b]] = hash;
    }
    let mut order: Vec<_> = (0..m).filter(|&b| starts[b] < starts[b + 1]).collect();
    order.sort_unstable_by_key(|&b| std::cmp::Reverse(starts[b + 1] - starts[b]));
    let mut used = vec![0u64; len.div_ceil(64)];
    let mut pilots = vec![0u16; m];
    let mut scratch = [0usize; 128];
    'bucket: for b in order {
        let group = &hashes[starts[b]..starts[b + 1]];
        let spots = scratch.get_mut(..group.len())?;
        'trial: for p in 0..=u16::MAX {
            let salt = pilot_hash(p);
            for (&hash, spot) in group.iter().zip(&mut *spots) {
                let i = slot(hash, salt, len);
                if used[i / 64] & (1 << (i % 64)) != 0 {
                    continue 'trial;
                }
                *spot = i;
            }
            for (j, &i) in spots.iter().enumerate() {
                if spots[..j].contains(&i) {
                    continue 'trial;
                }
            }
            for &i in &*spots {
                used[i / 64] |= 1 << (i % 64);
            }
            pilots[b] = p;
            continue 'bucket;
        }
        return None;
    }
    Some(pilots)
}

impl PthashMphf {
    pub fn build(keys: &[u64]) -> Result<Self> {
        Self::construct(keys, None)
    }
    pub fn build_parallel(keys: &[u64], pool: &WorkerPool) -> Result<Self> {
        Self::construct(keys, Some(pool))
    }

    fn construct(keys: &[u64], pool: Option<&WorkerPool>) -> Result<Self> {
        let len = keys.len();
        if len > u32::MAX as usize {
            return Err(Error::InvalidInput("too many MPHF keys"));
        }
        let n = len.div_ceil(PART_SIZE);
        let mut starts = vec![0usize; n + 1];
        for &k in keys {
            starts[reduce(mix64(k), n)] += 1;
        }
        let mut end = 0;
        for v in &mut starts {
            end += *v;
            *v = end;
        }
        let mut hashes = vec![0; len];
        for &k in keys {
            let h = mix64(k);
            let part = reduce(h, n);
            starts[part] -= 1;
            hashes[starts[part]] = h;
        }
        let results: Vec<_> = (0..n).map(|_| OnceLock::new()).collect();
        let build = |i: usize| {
            let base = starts[i];
            let _ = results[i].set(Partition::build(&hashes[base..starts[i + 1]], base));
        };
        match pool {
            Some(p) => p.parallel_for(n, build),
            None => (0..n).for_each(build),
        }
        let parts = results
            .into_iter()
            .map(|r| r.into_inner().ok_or(BAD)?)
            .collect::<Result<_>>()?;
        Ok(Self { len, parts })
    }

    #[inline]
    pub fn index(&self, key: u64) -> u64 {
        if self.parts.is_empty() {
            return 0;
        }
        let h = mix64(key);
        self.parts[reduce(h, self.parts.len())].index(h) as u64
    }

    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn ram_bytes(&self) -> usize {
        size_of::<Self>()
            + size_of_val(&*self.parts)
            + self
                .parts
                .iter()
                .map(|p| p.pilots.len() + size_of_val(&*p.ranks) + size_of_val(&*p.escapes))
                .sum::<usize>()
    }

    pub fn to_bytes(&self, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.len as u32).to_le_bytes());
        for p in &self.parts {
            out.extend_from_slice(&(p.len as u32).to_le_bytes());
            out.extend_from_slice(&p.seed.to_le_bytes());
            out.extend_from_slice(&p.pilots);
            for x in &p.escapes {
                out.extend_from_slice(&x.to_le_bytes());
            }
        }
        wire::finish(out);
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut data = wire::open(bytes, MAGIC)?;
        let len = u32::from_le_bytes(wire::take(&mut data)?) as usize;
        let n = len.div_ceil(PART_SIZE);
        if data.len() < 12 * n {
            return Err(BAD);
        }
        let mut parts = Vec::with_capacity(n);
        let mut base = 0;
        for _ in 0..n {
            let size = u32::from_le_bytes(wire::take(&mut data)?) as usize;
            if size > len - base {
                return Err(BAD);
            }
            let seed = u64::from_le_bytes(wire::take(&mut data)?);
            let (pilots, rest) = data.split_at_checked(buckets(size)).ok_or(BAD)?;
            data = rest;
            let mut escapes = Vec::new();
            for &p in pilots {
                if p == ESC {
                    let x = u16::from_le_bytes(wire::take(&mut data)?);
                    if x < u16::from(ESC) {
                        return Err(BAD);
                    }
                    escapes.push(x);
                }
            }
            parts.push(Partition::new(
                base,
                size,
                seed,
                pilots.into(),
                escapes.into_boxed_slice(),
            )?);
            base += size;
        }
        if base != len || !data.is_empty() {
            return Err(BAD);
        }
        Ok(Self {
            len,
            parts: parts.into_boxed_slice(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bijection_and_round_trip() -> Result<()> {
        let pool = WorkerPool::new(4);
        for n in [0, 1, 2, 7, 100, 10_000, 200_000] {
            let keys: Vec<_> = (0..n as u64).map(mix64).collect();
            let start = std::time::Instant::now();
            let serial = PthashMphf::build(&keys)?;
            let serial_time = start.elapsed();
            let start = std::time::Instant::now();
            let mph = PthashMphf::build_parallel(&keys, &pool)?;
            eprintln!(
                "mphf n={n} ram={} serial={serial_time:?} parallel={:?}",
                mph.ram_bytes(),
                start.elapsed()
            );
            assert_eq!(mph.len(), n);
            if n == 200_000 {
                assert!(mph.ram_bytes() < 120_000);
            }
            let mut bytes = Vec::new();
            mph.to_bytes(&mut bytes);
            let restored = PthashMphf::from_bytes(&bytes)?;
            let mut seen = vec![false; n];
            for key in keys {
                let i = mph.index(key) as usize;
                assert_eq!(i, serial.index(key) as usize);
                assert_eq!(i, restored.index(key) as usize);
                assert!(!std::mem::replace(&mut seen[i], true));
            }
            assert!(seen.iter().all(|&x| x));
            bytes[4] ^= 1;
            assert!(PthashMphf::from_bytes(&bytes).is_err());
        }
        assert!(PthashMphf::build(&[7, 7]).is_err());
        Ok(())
    }
}
