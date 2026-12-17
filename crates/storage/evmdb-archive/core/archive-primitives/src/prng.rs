/// Deterministic Xoshiro256++ PRNG seeded via SplitMix64 for DST and benchmarks.
#[derive(Debug, Clone)]
pub struct Prng {
    s: [u64; 4],
}

impl Prng {
    pub fn from_seed(seed: u64) -> Self {
        let mut z = seed;
        let mut next_sm = || {
            z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut x = z;
            x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            x ^ (x >> 31)
        };
        Self {
            s: [next_sm(), next_sm(), next_sm(), next_sm()],
        }
    }

    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        let result = (self.s[0].wrapping_add(self.s[3]))
            .rotate_left(23)
            .wrapping_add(self.s[0]);
        let t = self.s[1] << 17;
        self.s[2] ^= self.s[0];
        self.s[3] ^= self.s[1];
        self.s[1] ^= self.s[2];
        self.s[0] ^= self.s[3];
        self.s[2] ^= t;
        self.s[3] = self.s[3].rotate_left(45);
        result
    }

    #[inline]
    pub fn next_u32(&mut self) -> u32 {
        (self.next_u64() >> 32) as u32
    }

    #[inline]
    pub fn next_range(&mut self, upper: u64) -> u64 {
        // Multiply-high range reduction; upper == 0 returns zero.
        ((self.next_u64() as u128 * upper as u128) >> 64) as u64
    }

    #[inline]
    pub fn gen_bool_bps(&mut self, bps: u16) -> bool {
        self.next_range(10_000) < u64::from(bps)
    }

    pub fn fill_bytes(&mut self, dst: &mut [u8]) {
        let (chunks, rem) = dst.as_chunks_mut::<8>();
        for c in chunks {
            c.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        if !rem.is_empty() {
            let b = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&b[..rem.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_stream_and_range_endpoints() {
        let mut rng = Prng::from_seed(0);
        let mut copy = rng.clone();
        let mut bytes = [0; 19];
        rng.fill_bytes(&mut bytes);
        for chunk in bytes.chunks_mut(8) {
            assert_eq!(chunk, &copy.next_u64().to_le_bytes()[..chunk.len()]);
        }
        assert_eq!(rng.next_u32(), copy.next_u32());
        for _ in 0..100 {
            assert!(rng.next_range(17) < 17);
            assert!(!rng.gen_bool_bps(0));
            assert!(rng.gen_bool_bps(10_000));
        }
    }
}
