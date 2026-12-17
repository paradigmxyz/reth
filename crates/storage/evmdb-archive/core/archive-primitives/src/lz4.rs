//! Raw LZ4 blocks (no frame header, dictionary, or length prefix).
//! Vec APIs replace their output; slice APIs never allocate and return the
//! length of the written prefix. Discard partial output on error.

use crate::{Error, Result};

const MIN_MATCH: usize = 4;
const LAST_LITERALS: usize = 5;
const MATCH_LIMIT: usize = 12;
const HASH_BITS: u32 = 14;
const SHORT: Error = Error::InvalidInput("LZ4 destination too short");
const TRUNCATED: Error = Error::Corrupt("truncated LZ4 block");

pub const fn max_compressed_len(src_len: usize) -> usize {
    src_len.saturating_add(src_len / 255).saturating_add(16)
}

fn prepare(dst: &mut Vec<u8>, size: usize) -> Result<()> {
    dst.clear();
    dst.try_reserve(size)
        .map_err(|_| Error::InvalidInput("LZ4 buffer too large"))?;
    dst.resize(size, 0);
    Ok(())
}

pub fn compress(src: &[u8], dst: &mut Vec<u8>) -> Result<usize> {
    check_size(src.len())?;
    prepare(dst, max_compressed_len(src.len()))?;
    let len = compress_into(src, dst)?;
    dst.truncate(len);
    Ok(len)
}

fn check_size(len: usize) -> Result<()> {
    if len > u32::MAX as usize {
        return Err(Error::InvalidInput("LZ4 block too large"));
    }
    Ok(())
}

struct Writer<'a> {
    bytes: &'a mut [u8],
    pos: usize,
}

impl Writer<'_> {
    fn put(&mut self, data: &[u8]) -> Result<()> {
        let end = self.pos + data.len();
        self.bytes
            .get_mut(self.pos..end)
            .ok_or(SHORT)?
            .copy_from_slice(data);
        self.pos = end;
        Ok(())
    }

    fn extension(&mut self, len: usize) -> Result<()> {
        if len >= 15 {
            let extra = len - 15;
            let end = self.pos + extra / 255;
            self.bytes.get_mut(self.pos..end).ok_or(SHORT)?.fill(255);
            self.pos = end;
            self.put(&[(extra % 255) as u8])?;
        }
        Ok(())
    }

    fn literals(&mut self, data: &[u8], match_code: usize) -> Result<()> {
        self.put(&[((data.len().min(15) << 4) | match_code.min(15)) as u8])?;
        self.extension(data.len())?;
        self.put(data)
    }
}

#[inline]
fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[inline]
fn hash(x: u32) -> usize {
    (x.wrapping_mul(0x9e37_79b1) >> (32 - HASH_BITS)) as usize
}

fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    let mut len = 0;
    for (&x, &y) in a.as_chunks::<8>().0.iter().zip(b.as_chunks::<8>().0) {
        let diff = u64::from_le_bytes(x) ^ u64::from_le_bytes(y);
        if diff != 0 {
            return len + (diff.trailing_zeros() / 8) as usize;
        }
        len += 8;
    }
    len + a[len..]
        .iter()
        .zip(&b[len..])
        .take_while(|(x, y)| x == y)
        .count()
}

pub fn compress_into(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    check_size(src.len())?;
    let mut out = Writer { bytes: dst, pos: 0 };
    let mut anchor = 0;
    if src.len() > MATCH_LIMIT {
        // Zero is a valid previous position for every probe, starting at 1.
        let mut table = [0u32; 1 << HASH_BITS];
        let mut pos = 1;
        let match_end = src.len() - LAST_LITERALS;
        while pos <= src.len() - MATCH_LIMIT {
            let key = word(&src[pos..]);
            let prev = core::mem::replace(&mut table[hash(key)], pos as u32) as usize;
            let distance = pos - prev;
            if distance > u16::MAX as usize || word(&src[prev..]) != key {
                pos += 1;
                continue;
            }
            let extra = common_prefix(&src[pos + MIN_MATCH..match_end], &src[prev + MIN_MATCH..]);
            out.literals(&src[anchor..pos], extra)?;
            out.put(&(distance as u16).to_le_bytes())?;
            out.extension(extra)?;
            pos += MIN_MATCH + extra;
            anchor = pos;
            // Populate a nearby position so adjacent matches can start immediately.
            table[hash(word(&src[pos - 2..]))] = (pos - 2) as u32;
        }
    }
    out.literals(&src[anchor..], 0)?;
    Ok(out.pos)
}

pub fn decompress(src: &[u8], expected_len: usize, dst: &mut Vec<u8>) -> Result<usize> {
    // Each additional length byte contributes at most 255 output bytes.
    if expected_len > src.len().saturating_mul(255) {
        return Err(Error::Corrupt("impossible LZ4 output length"));
    }
    prepare(dst, expected_len)?;
    let len = decompress_into(src, dst)?;
    if len != expected_len {
        return Err(Error::Corrupt("unexpected LZ4 output length"));
    }
    Ok(len)
}

pub(crate) fn length(src: &mut &[u8], code: u8) -> Result<usize> {
    let mut len = usize::from(code);
    if code == 15 {
        loop {
            let byte = src.split_off_first().ok_or(TRUNCATED)?;
            len = len
                .checked_add(usize::from(*byte))
                .ok_or(Error::Corrupt("LZ4 length overflow"))?;
            if *byte != 255 {
                break;
            }
        }
    }
    Ok(len)
}

pub fn decompress_into(src: &[u8], dst: &mut [u8]) -> Result<usize> {
    decode::<false>(src, &[], &[], dst)
}

/// Same LZ4 grammar and match checks, with literals and offsets taken
/// directly from their own entropy streams rather than reassembling a block.
pub(crate) fn decompress_split(
    control: &[u8],
    offsets: &[u8],
    literals: &[u8],
    dst: &mut [u8],
) -> Result<usize> {
    decode::<true>(control, offsets, literals, dst)
}

fn decode<'a, const SPLIT: bool>(
    mut src: &'a [u8],
    mut offsets: &'a [u8],
    mut literals: &'a [u8],
    dst: &mut [u8],
) -> Result<usize> {
    let mut pos = 0;
    let mut last_match = None;
    loop {
        let token = *src.split_off_first().ok_or(TRUNCATED)?;
        let n = length(&mut src, token >> 4)?;
        let data = if SPLIT { &mut literals } else { &mut src };
        let data = data.split_off(..n).ok_or(TRUNCATED)?;
        dst[pos..].get_mut(..n).ok_or(SHORT)?.copy_from_slice(data);
        pos += n;
        if src.is_empty() {
            if !offsets.is_empty()
                || !literals.is_empty()
                || token & 15 != 0
                || last_match
                    .is_some_and(|start: usize| n < LAST_LITERALS || pos - start < MATCH_LIMIT)
            {
                return Err(Error::Corrupt("invalid LZ4 final sequence"));
            }
            return Ok(pos);
        }

        let offset = if SPLIT { &mut offsets } else { &mut src };
        let offset = offset.split_off(..2).ok_or(TRUNCATED)?;
        let distance = u16::from_le_bytes([offset[0], offset[1]]) as usize;
        if distance == 0 || distance > pos {
            return Err(Error::Corrupt("invalid LZ4 offset"));
        }
        let extra = length(&mut src, token & 15)?;
        let n = extra
            .checked_add(MIN_MATCH)
            .ok_or(Error::Corrupt("LZ4 match overflow"))?;
        if n > dst.len() - pos {
            return Err(SHORT);
        }
        last_match = Some(pos);
        let start = pos - distance;
        if distance == 1 {
            let byte = dst[start];
            dst[pos..pos + n].fill(byte);
        } else {
            // An overlapping match repeats its own prefix. Double the amount
            // available each step, without reading unwritten output.
            let end = pos + n;
            while pos < end {
                let take = (end - pos).min(pos - start);
                dst.copy_within(start..start + take, pos);
                pos += take;
            }
            continue;
        }
        pos += n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Prng;

    fn round_trip(src: &[u8]) -> usize {
        let mut compressed = vec![222; 10];
        let size = compress(src, &mut compressed).unwrap();
        assert_eq!(size, compressed.len());
        assert!(size <= max_compressed_len(src.len()));
        let mut exact = vec![0; size];
        assert_eq!(compress_into(src, &mut exact).unwrap(), size);
        assert_eq!(exact, compressed);
        assert!(compress_into(src, &mut exact[..size - 1]).is_err());
        let mut decoded = vec![222; 10];
        assert_eq!(
            decompress(&compressed, src.len(), &mut decoded).unwrap(),
            src.len()
        );
        assert_eq!(decoded, src);
        if !src.is_empty() {
            assert!(decompress_into(&compressed, &mut decoded[1..]).is_err());
        }
        decoded.resize(src.len() + 1, 0xaa);
        assert_eq!(
            decompress_into(&compressed, &mut decoded).unwrap(),
            src.len()
        );
        assert_eq!(decoded[src.len()], 0xaa);
        assert!(decompress(&compressed, src.len() + 1, &mut decoded).is_err());
        size
    }

    #[test]
    fn tiny_incompressible_and_extension_boundaries() {
        let mut random = vec![0; 256 * 1024];
        Prng::from_seed(42).fill_bytes(&mut random);
        for n in (0..=40).chain([269, 270, 271, 524, 525, 526, 65535, 65536, random.len()]) {
            round_trip(&random[..n]);
            round_trip(&vec![0; n]);
        }
        assert_eq!(max_compressed_len(usize::MAX), usize::MAX);
    }

    #[test]
    fn repetitive_receipts_and_changesets() {
        let mut payload = Vec::new();
        for i in 0..4096u64 {
            payload.extend_from_slice(&[0xf9, 1, 0, 1, 0x82, 0x52, 0x08]);
            payload.extend_from_slice(&[0; 256]);
            payload.extend_from_slice(&[0x57; 20]);
            payload.extend_from_slice(&[0xab; 32]);
            payload.extend_from_slice(&i.to_be_bytes());
        }
        assert!(round_trip(&payload) < payload.len() / 8);
        for n in 2..32 {
            let pattern: Vec<u8> = (0..n).collect();
            round_trip(&pattern.repeat(1024));
        }
    }

    #[test]
    fn known_blocks_and_overlap() {
        let mut compressed = Vec::new();
        compress(&[], &mut compressed).unwrap();
        assert_eq!(compressed, [0]);
        compress(b"abc", &mut compressed).unwrap();
        assert_eq!(compressed, b"\x30abc");
        let block = b"\x44abcd\x04\x00\x50hello";
        let mut dst = [0; 17];
        assert_eq!(decompress_into(block, &mut dst).unwrap(), dst.len());
        assert_eq!(&dst, b"abcdabcdabcdhello");
        for end in 0..block.len() {
            assert!(decompress(&block[..end], dst.len(), &mut compressed).is_err());
        }
    }

    #[test]
    fn rejects_malformed_lengths_offsets_and_tails() {
        let invalid: &[&[u8]] = &[
            &[],
            &[1],
            &[0xf0],
            &[0xf0, 255, 255],
            &[0x20, 0],
            &[0, 0],
            &[0, 0, 0],
            &[0x10, 1, 2, 0],
            &[0x1f, 1, 1, 0, 255],
            &[0x10, 1, 1, 0, 0],
            &[0x10, 1, 1, 0, 0x50, 1, 2, 3, 4, 5],
        ];
        for block in invalid {
            assert!(decompress_into(block, &mut [0; 1024]).is_err(), "{block:?}");
        }
        assert!(decompress(&[0], usize::MAX, &mut Vec::new()).is_err());
        let mut rng = Prng::from_seed(8);
        let mut input = [0; 256];
        for _ in 0..10_000 {
            rng.fill_bytes(&mut input);
            let len = rng.next_range(257) as usize;
            let _ = decompress_into(&input[..len], &mut [0; 512]);
        }
    }
}
