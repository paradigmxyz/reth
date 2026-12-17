//! Graf & Lemire's three-way binary fuse filter. Each edge connects three
//! consecutive power-of-two segments, allowing the peel to start at both ends.
use crate::{Error, Result, checksum::mix64, wire};

const MAGIC: &[u8; 4] = b"BF16";
const BAD: Error = Error::Corrupt("invalid fuse geometry");

#[derive(Debug, Clone)]
enum Table {
    Exact(Box<[u64]>),
    Fuse {
        seed: u64,
        segment: usize,
        cells: Box<[u16]>,
    },
}

#[derive(Debug, Clone)]
pub struct BinaryFuse16(Table);

#[inline]
fn positions(h: u64, segment: usize, len: usize) -> [usize; 3] {
    let span = len - 2 * segment;
    let base = ((u128::from(h) * span as u128) >> 64) as usize;
    let mask = segment - 1;
    [
        base,
        (base + segment) ^ ((h >> 18) as usize & mask),
        (base + 2 * segment) ^ (h as usize & mask),
    ]
}

#[inline]
fn fingerprint(h: u64) -> u16 {
    (h ^ (h >> 32)) as u16
}

impl BinaryFuse16 {
    pub fn build(keys: &[u64]) -> Result<Self> {
        let n = keys.len();
        if n < 32 {
            return Ok(Self::exact(keys));
        }
        // Segment-size heuristic from the binary fuse construction. Smaller
        // samples need extra slack for finite-size fluctuations.
        let segment = 1usize << ((n as f64).log(3.33) + 2.25).min(18.0) as u32;
        let factor = (0.875 + 0.25 * 400_000f64.ln() / (n as f64).ln()).max(1.125);
        let segments = ((n as f64 * factor).ceil() as usize)
            .div_ceil(segment)
            .max(3);
        for growth in 0..4 {
            let slots = (segments + growth) * segment;
            if slots > u32::MAX as usize {
                break;
            }
            for attempt in 0..8 {
                let seed = mix64((growth * 8 + attempt + 1) as u64);
                if let Some(cells) = peel(keys, seed, segment, slots) {
                    return Ok(Self(Table::Fuse {
                        seed,
                        segment,
                        cells,
                    }));
                }
            }
        }
        // An adversarial graph or duplicate inputs must not cause false negatives.
        Ok(Self::exact(keys))
    }

    fn exact(keys: &[u64]) -> Self {
        let mut sorted = keys.to_vec();
        sorted.sort_unstable();
        sorted.dedup();
        Self(Table::Exact(sorted.into_boxed_slice()))
    }

    #[inline]
    pub fn contains(&self, key: u64) -> bool {
        match &self.0 {
            Table::Exact(keys) => keys.binary_search(&key).is_ok(),
            Table::Fuse {
                seed,
                segment,
                cells,
            } => {
                let h = mix64(key.wrapping_add(*seed));
                let [a, b, c] = positions(h, *segment, cells.len());
                cells[a] ^ cells[b] ^ cells[c] == fingerprint(h)
            }
        }
    }

    pub fn ram_bytes(&self) -> usize {
        size_of::<Self>()
            + match &self.0 {
                Table::Exact(v) => size_of_val(&**v),
                Table::Fuse { cells, .. } => size_of_val(&**cells),
            }
    }

    /// Replace out with the versioned little-endian representation.
    pub fn to_bytes(&self, out: &mut Vec<u8>) {
        out.clear();
        out.extend_from_slice(MAGIC);
        match &self.0 {
            Table::Exact(keys) => {
                out.extend_from_slice(&0u32.to_le_bytes());
                for key in keys {
                    out.extend_from_slice(&key.to_le_bytes());
                }
            }
            Table::Fuse {
                seed,
                segment,
                cells,
            } => {
                out.extend_from_slice(&(*segment as u32).to_le_bytes());
                out.extend_from_slice(&seed.to_le_bytes());
                for v in cells {
                    out.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        wire::finish(out);
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let mut data = wire::open(bytes, MAGIC)?;
        let segment = u32::from_le_bytes(wire::take(&mut data)?) as usize;
        if segment == 0 {
            let (words, rest) = data.as_chunks::<8>();
            if !rest.is_empty() {
                return Err(BAD);
            }
            let keys: Box<[_]> = words.iter().copied().map(u64::from_le_bytes).collect();
            if keys.windows(2).any(|w| w[0] >= w[1]) {
                return Err(BAD);
            }
            return Ok(Self(Table::Exact(keys)));
        }
        let seed = u64::from_le_bytes(wire::take(&mut data)?);
        let (words, rest) = data.as_chunks::<2>();
        if !segment.is_power_of_two()
            || segment > 1 << 18
            || !rest.is_empty()
            || words.len() < 3 * segment
            || !words.len().is_multiple_of(segment)
        {
            return Err(BAD);
        }
        let cells = words.iter().copied().map(u16::from_le_bytes).collect();
        Ok(Self(Table::Fuse {
            seed,
            segment,
            cells,
        }))
    }
}

fn peel(keys: &[u64], seed: u64, segment: usize, slots: usize) -> Option<Box<[u16]>> {
    // A degree-one vertex's XOR identifies its only remaining edge without
    // storing adjacency lists. Queue entries can go stale during the peel.
    let mut degree = vec![0u32; slots];
    let mut hashes = vec![0u64; slots];
    for key in keys {
        let h = mix64(key.wrapping_add(seed));
        for i in positions(h, segment, slots) {
            degree[i] += 1;
            hashes[i] ^= h;
        }
    }
    let mut queue = Vec::with_capacity(slots);
    for (i, &d) in degree.iter().enumerate() {
        if d == 1 {
            queue.push(i as u32);
        }
    }
    let mut stack = Vec::with_capacity(keys.len());
    while let Some(vertex) = queue.pop() {
        let i = vertex as usize;
        if degree[i] == 0 {
            continue;
        }
        let h = hashes[i];
        stack.push((h, vertex));
        for j in positions(h, segment, slots) {
            degree[j] -= 1;
            hashes[j] ^= h;
            if degree[j] == 1 {
                queue.push(j as u32);
            }
        }
    }
    if stack.len() != keys.len() {
        return None;
    }
    let mut cells = vec![0u16; slots];
    for (h, vertex) in stack.into_iter().rev() {
        let [a, b, c] = positions(h, segment, slots);
        cells[vertex as usize] = fingerprint(h) ^ cells[a] ^ cells[b] ^ cells[c];
    }
    Some(cells.into_boxed_slice())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn round_trip_rates_and_size() -> Result<()> {
        for n in [0, 1, 2, 17, 32, 100, 10_000, 200_000] {
            let keys: Vec<_> = (0..n).map(mix64).collect();
            let f = BinaryFuse16::build(&keys)?;
            let mut bytes = Vec::new();
            f.to_bytes(&mut bytes);
            let restored = BinaryFuse16::from_bytes(&bytes)?;
            assert!(keys.iter().all(|&k| f.contains(k) && restored.contains(k)));
            let fp = (n..n + 1_000_000)
                .filter(|&k| restored.contains(mix64(k)))
                .count();
            eprintln!(
                "fuse n={n} ram={} false positives={fp}/1000000",
                f.ram_bytes()
            );
            assert!(fp < 50);
            if n == 200_000 {
                assert!(f.ram_bytes() <= 470_000);
            }
            bytes[4] ^= 1;
            assert!(BinaryFuse16::from_bytes(&bytes).is_err());
        }
        Ok(())
    }
}
