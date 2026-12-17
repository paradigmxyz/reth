//! Order-0 byte rANS and adaptive archive blocks. All APIs replace `dst`;
//! discard its contents on error. Lengths, states and checksums are LE u32.
//!
//! A nonempty rANS block contains a 256-bit presence map (LSB first), decoded
//! length, base-128 frequencies in symbol order (last inferred), four states,
//! interleaved renormalization bytes, and CRC32C of all preceding bytes.
//! The empty rANS block has no bytes. Raw and LZ4 blocks use the existing
//! unframed representations and rely on the enclosing archive for integrity.

use crate::{Error, Result, crc32c, lz4, wire};
use std::sync::LazyLock;

pub const CODEC_RAW: u8 = 0;
pub const CODEC_LZ4: u8 = 1;
pub const CODEC_RANS: u8 = 2;
pub const CODEC_LZ4_RANS: u8 = 3;
pub const CODEC_SPLIT_LZ4_RANS: u8 = 4;

const PROB_BITS: u32 = 12;
const PROB_SCALE: usize = 1 << PROB_BITS;
const RANS_L: u32 = 1 << 23;
const MIN_BLOCK: usize = 32 + 4 + 16 + 4;
const BAD_LENGTH: Error = Error::Corrupt("invalid block length");
const BAD_MODEL: Error = Error::Corrupt("invalid rANS frequency table");
const BAD_STATE: Error = Error::Corrupt("invalid rANS state");
const TOO_LARGE: Error = Error::InvalidInput("block too large");

struct Model {
    freq: [u16; 256],
    cum_freq: [u16; 256],
}

// Marginal coding gain of adding one count to a symbol at frequency f,
// in nats per occurrence. Built once, not once per frame.
static GAIN: LazyLock<[f64; PROB_SCALE + 1]> =
    LazyLock::new(|| std::array::from_fn(|f| (1.0 / f as f64).ln_1p()));

fn histogram(src: &[u8]) -> [u32; 256] {
    let mut counts = [[0u32; 256]; 4];
    let (groups, tail) = src.as_chunks::<4>();
    for group in groups {
        for i in 0..4 {
            counts[i][group[i] as usize] += 1;
        }
    }
    for &b in tail {
        counts[0][b as usize] += 1;
    }
    std::array::from_fn(|i| counts[0][i] + counts[1][i] + counts[2][i] + counts[3][i])
}

impl Model {
    fn new(freq: [u16; 256]) -> Self {
        let mut total = 0;
        let cum_freq = std::array::from_fn(|i| {
            let base = total;
            total += freq[i];
            base
        });
        debug_assert_eq!(usize::from(total), PROB_SCALE);
        Self { freq, cum_freq }
    }

    // Start at the unconstrained optimum with a price of n/4096 per
    // count. Marginal gains decrease monotonically, so we need only add
    // the best remaining counts OR drop the cheapest ones, never both.
    fn normalized(counts: &[u32; 256], len: usize) -> Self {
        let gain = &*GAIN;
        let price = len as f64 / PROB_SCALE as f64;
        let mut total = 0;
        let mut weights = [0.0; 256];
        let mut freq = [0u16; 256];
        for i in 0..256 {
            let n = counts[i];
            if n == 0 {
                continue;
            }
            weights[i] = f64::from(n);
            let mut f = (weights[i] / price) as usize;
            if f == 0 || weights[i] * gain[f] > price {
                f += 1;
            }
            freq[i] = f as u16;
            total += f;
        }
        while total != PROB_SCALE {
            let add = total < PROB_SCALE;
            let mut best = f64::NEG_INFINITY;
            let mut symbol = 0;
            for (i, &f) in freq.iter().enumerate() {
                if f == 0 || (!add && f == 1) {
                    continue;
                }
                let score = if add {
                    weights[i] * gain[f as usize]
                } else {
                    -weights[i] * gain[f as usize - 1]
                };
                if score > best {
                    best = score;
                    symbol = i;
                }
            }
            if add {
                freq[symbol] += 1;
                total += 1;
            } else {
                freq[symbol] -= 1;
                total -= 1;
            }
        }
        Self::new(freq)
    }

    // Lower bound, not a heuristic: after flushing b bytes, the encoder
    // quotient q is at least 2048. The new state is >= q*4096, while the
    // old state was < (q+1)*freq*256^b. Thus each step saves at most
    // log2(2049/2048) < 1/1024 bit over ideal cost. Four terminal states
    // can absorb at most four bytes. Count only one byte per explicit freq.
    fn lower_bound(&self, counts: &[u32; 256]) -> usize {
        static COST: LazyLock<[u16; PROB_SCALE + 1]> = LazyLock::new(|| {
            std::array::from_fn(|f| (1024.0 * (PROB_SCALE as f64 / f as f64).log2()) as u16)
        });
        let cost = &*COST;
        let mut units = 0i64;
        let mut bytes = MIN_BLOCK - 4 - 1;
        for (&n, &f) in counts.iter().zip(&self.freq) {
            if n != 0 {
                bytes += 1;
                units += i64::from(n) * (i64::from(cost[f as usize]) - 1);
            }
        }
        bytes + (units.max(0) / 8192) as usize
    }

    fn write(&self, len: u32, dst: &mut Vec<u8>) {
        dst.resize(32, 0);
        dst.extend_from_slice(&len.to_le_bytes());
        for (i, &f) in self.freq.iter().enumerate() {
            if f == 0 {
                continue;
            }
            dst[i / 8] |= 1 << (i % 8);
            if usize::from(self.cum_freq[i] + f) < PROB_SCALE {
                if f < 128 {
                    dst.push(f as u8);
                } else {
                    dst.push(f as u8 | 128);
                    dst.push((f >> 7) as u8);
                }
            }
        }
    }

    fn read(src: &mut &[u8], expected_len: usize) -> Result<Self> {
        let bitmap = wire::take::<32>(src)?;
        if u32::from_le_bytes(wire::take(src)?) as usize != expected_len {
            return Err(BAD_LENGTH);
        }
        let mut left = bitmap.iter().map(|v| v.count_ones()).sum::<u32>();
        if left == 0 || left as usize > expected_len {
            return Err(BAD_MODEL);
        }
        let mut remaining = PROB_SCALE as u16;
        let mut freq = [0; 256];
        for (i, f) in freq.iter_mut().enumerate() {
            if bitmap[i / 8] & (1 << (i % 8)) == 0 {
                continue;
            }
            left -= 1;
            if left == 0 {
                *f = remaining;
                break;
            }
            let lo = *src.split_off_first().ok_or(BAD_MODEL)?;
            let mut n = u16::from(lo);
            if lo >= 128 {
                let hi = *src.split_off_first().ok_or(BAD_MODEL)?;
                if hi == 0 {
                    return Err(BAD_MODEL);
                }
                n = u16::from(lo & 127) | (u16::from(hi) << 7);
            }
            if n == 0 || n >= remaining {
                return Err(BAD_MODEL);
            }
            remaining -= n;
            *f = n;
        }
        Ok(Self::new(freq))
    }
}

#[derive(Clone, Copy, Default)]
struct Encoder {
    limit: u32,
    reciprocal: u32,
    shift: u32,
    freq: u32,
    base: u32,
}

impl Encoder {
    fn new(f: u16, base: u16) -> Self {
        if f == 0 {
            return Self::default();
        }
        let freq = u32::from(f);
        // x < 2^31: rounding this reciprocal up introduces less than 1/f
        // of error, so the multiply-shift gives the exact integer quotient.
        let shift = 31 + freq.next_power_of_two().ilog2();
        Self {
            limit: ((RANS_L >> PROB_BITS) << 8) * freq,
            reciprocal: (1u64 << shift).div_ceil(u64::from(freq)) as u32,
            shift,
            freq,
            base: u32::from(base),
        }
    }

    #[inline(always)]
    fn put(self, mut x: u32, dst: &mut Vec<u8>) -> u32 {
        while x >= self.limit {
            dst.push(x as u8);
            x >>= 8;
        }
        let q = ((u64::from(x) * u64::from(self.reciprocal)) >> self.shift) as u32;
        (q << PROB_BITS) + (x - q * self.freq) + self.base
    }
}

/// Encode an order-0 rANS block, without a codec tag.
pub fn rans_compress(src: &[u8], dst: &mut Vec<u8>) -> Result<usize> {
    encode_candidate(src, dst, usize::MAX)
}

// Only a result strictly below the caller's limit guarantees a payload.
fn encode_candidate(src: &[u8], dst: &mut Vec<u8>, limit: usize) -> Result<usize> {
    dst.clear();
    if src.is_empty() {
        return Ok(0);
    }
    let len = u32::try_from(src.len()).map_err(|_| TOO_LARGE)?;
    let counts = histogram(src);
    let model = Model::normalized(&counts, src.len());
    if limit != usize::MAX && model.lower_bound(&counts) >= limit {
        return Ok(limit);
    }
    if model.freq[src[0] as usize] as usize == PROB_SCALE {
        model.write(len, dst);
        for _ in 0..4 {
            dst.extend_from_slice(&RANS_L.to_le_bytes());
        }
        wire::finish(dst);
        return Ok(dst.len());
    }
    let enc: [Encoder; 256] =
        std::array::from_fn(|i| Encoder::new(model.freq[i], model.cum_freq[i]));
    dst.try_reserve(src.len().saturating_add(320))
        .map_err(|_| TOO_LARGE)?;
    model.write(len, dst);
    let start = dst.len();
    dst.resize(start + 16, 0);
    let mut states = [RANS_L; 4];
    let (groups, tail) = src.as_chunks::<4>();
    for i in (0..tail.len()).rev() {
        states[i] = enc[tail[i] as usize].put(states[i], dst);
    }
    for group in groups.iter().rev() {
        for i in (0..4).rev() {
            states[i] = enc[group[i] as usize].put(states[i], dst);
        }
    }
    for (out, state) in dst[start..start + 16]
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(states)
    {
        out.copy_from_slice(&state.to_le_bytes());
    }
    dst[start + 16..].reverse();
    wire::finish(dst);
    Ok(dst.len())
}

struct Decoder {
    symbol_lut: [u8; PROB_SCALE],
    // Expand (frequency, slot - cumulative frequency) once to avoid
    // dependent table lookups in the inner loop.
    step: [u32; PROB_SCALE],
}

impl Decoder {
    fn new(model: &Model) -> Self {
        let mut table = Self {
            symbol_lut: [0; PROB_SCALE],
            step: [0; PROB_SCALE],
        };
        for (i, &f) in model.freq.iter().enumerate() {
            let base = model.cum_freq[i] as usize;
            for j in 0..f as usize {
                table.symbol_lut[base + j] = i as u8;
                table.step[base + j] = (u32::from(f) << 16) | j as u32;
            }
        }
        table
    }

    #[inline(always)]
    fn advance(&self, x: u32, byte: &mut u8) -> u32 {
        let slot = x as usize & (PROB_SCALE - 1);
        *byte = self.symbol_lut[slot];
        let step = self.step[slot];
        (x >> PROB_BITS) * (step >> 16) + (step & 0xffff)
    }

    fn decode(&self, mut states: [u32; 4], mut input: &[u8], dst: &mut [u8]) -> Result<()> {
        let (groups, tail) = dst.as_chunks_mut::<4>();
        for out in groups {
            for i in 0..4 {
                states[i] = self.advance(states[i], &mut out[i]);
            }
            // Each state needs at most two bytes (x >= RANS_L / 4096).
            if let Some(next) = input.first_chunk::<8>() {
                let mut pos = 0;
                for state in &mut states {
                    let n = usize::from(*state < RANS_L) + usize::from(*state < RANS_L >> 8);
                    let bytes = u16::from_be_bytes([next[pos], next[pos + 1]]);
                    *state = (*state << (8 * n)) | (u32::from(bytes) >> (16 - 8 * n));
                    pos += n;
                }
                input = &input[pos..];
            } else {
                for state in &mut states {
                    renorm(state, &mut input)?;
                }
            }
        }
        for (byte, state) in tail.iter_mut().zip(&mut states) {
            *state = self.advance(*state, byte);
            renorm(state, &mut input)?;
        }
        if states != [RANS_L; 4] || !input.is_empty() {
            return Err(BAD_STATE);
        }
        Ok(())
    }
}

#[inline]
fn renorm(x: &mut u32, input: &mut &[u8]) -> Result<()> {
    while *x < RANS_L {
        *x = (*x << 8) | u32::from(*input.split_off_first().ok_or(BAD_STATE)?);
    }
    Ok(())
}

fn checked_body(src: &[u8]) -> Result<&[u8]> {
    let (body, checksum) = src.split_last_chunk::<4>().ok_or(BAD_LENGTH)?;
    if crc32c(body) != u32::from_le_bytes(*checksum) {
        return Err(Error::Corrupt("rANS checksum mismatch"));
    }
    Ok(body)
}

/// Decode exactly one rANS block. Reject damaged, short or trailing data.
pub fn rans_decompress(src: &[u8], expected_len: usize, dst: &mut Vec<u8>) -> Result<usize> {
    dst.clear();
    if expected_len == 0 && src.is_empty() {
        return Ok(0);
    }
    if expected_len == 0 || src.len() < MIN_BLOCK {
        return Err(BAD_LENGTH);
    }
    let mut input = checked_body(src)?;
    let model = Model::read(&mut input, expected_len)?;
    let mut states = [0; 4];
    for x in &mut states {
        *x = u32::from_le_bytes(wire::take(&mut input)?);
        if !(RANS_L..RANS_L << 8).contains(x) {
            return Err(BAD_STATE);
        }
    }
    dst.try_reserve(expected_len).map_err(|_| BAD_LENGTH)?;
    if let Some(single) = model
        .freq
        .iter()
        .position(|&f| usize::from(f) == PROB_SCALE)
    {
        if states != [RANS_L; 4] || !input.is_empty() {
            return Err(BAD_STATE);
        }
        dst.resize(expected_len, single as u8);
    } else {
        dst.resize(expected_len, 0);
        Decoder::new(&model).decode(states, input, dst)?;
    }
    Ok(expected_len)
}

// Split format: one rANS flag bit per stream, two stored u32 lengths,
// controls (tokens + length extensions), offsets, literals, outer CRC32C.
// The third length is implicit. Keep incompressible streams verbatim.
fn compress_split(mut lz: &[u8], dst: &mut Vec<u8>) -> Result<usize> {
    let mut control = Vec::new();
    let mut offsets = Vec::new();
    let mut literals = Vec::with_capacity(lz.len());
    while !lz.is_empty() {
        let start = lz;
        let token = *lz.split_off_first().ok_or(BAD_LENGTH)?;
        let n = lz4::length(&mut lz, token >> 4)?;
        control.extend_from_slice(&start[..start.len() - lz.len()]);
        literals.extend_from_slice(lz.split_off(..n).ok_or(BAD_LENGTH)?);
        if lz.is_empty() {
            break;
        }
        offsets.extend_from_slice(lz.split_off(..2).ok_or(BAD_LENGTH)?);
        let start = lz;
        lz4::length(&mut lz, token & 15)?;
        control.extend_from_slice(&start[..start.len() - lz.len()]);
    }

    dst.clear();
    dst.resize(9, 0);
    let mut encoded = Vec::new();
    for (i, stream) in [control, offsets, literals].into_iter().enumerate() {
        let payload = if stream.len() > MIN_BLOCK
            && encode_candidate(&stream, &mut encoded, stream.len())? < stream.len()
        {
            dst[0] |= 1 << i;
            &encoded
        } else {
            &stream
        };
        if i < 2 {
            let len = u32::try_from(payload.len()).map_err(|_| TOO_LARGE)?;
            dst[1 + i * 4..5 + i * 4].copy_from_slice(&len.to_le_bytes());
        }
        dst.extend_from_slice(payload);
    }
    wire::finish(dst);
    Ok(dst.len())
}

fn decompress_split(src: &[u8], expected_len: usize, dst: &mut Vec<u8>) -> Result<usize> {
    let mut input = checked_body(src)?;
    let flags = *input.split_off_first().ok_or(BAD_LENGTH)?;
    if flags & !7 != 0 {
        return Err(Error::Corrupt("invalid stream flags"));
    }
    let control_len = u32::from_le_bytes(wire::take(&mut input)?) as usize;
    let offset_len = u32::from_le_bytes(wire::take(&mut input)?) as usize;
    let mut streams = [
        input.split_off(..control_len).ok_or(BAD_LENGTH)?,
        input.split_off(..offset_len).ok_or(BAD_LENGTH)?,
        input,
    ];
    let mut buffers = [Vec::new(), Vec::new(), Vec::new()];
    let mut len = 0usize;
    for (i, (stream, buf)) in streams.iter_mut().zip(&mut buffers).enumerate() {
        let compressed = flags & (1 << i) != 0;
        let n = if compressed {
            rans_len(stream)?
        } else {
            stream.len()
        };
        len = len.checked_add(n).ok_or(BAD_LENGTH)?;
        if len > lz4::max_compressed_len(expected_len) {
            return Err(BAD_LENGTH);
        }
        if compressed {
            rans_decompress(stream, n, buf)?;
            *stream = buf;
        }
    }
    if expected_len > len.saturating_mul(255) {
        return Err(BAD_LENGTH);
    }
    dst.clear();
    dst.try_reserve(expected_len).map_err(|_| BAD_LENGTH)?;
    dst.resize(expected_len, 0);
    let [control, offsets, literals] = streams;
    if lz4::decompress_split(control, offsets, literals, dst).map_err(|_| BAD_LENGTH)?
        != expected_len
    {
        return Err(BAD_LENGTH);
    }
    Ok(expected_len)
}

/// Replace `dst` with the strictly smallest payload (raw on ties), returning
/// (codec ID, payload length). The codec ID is **not** included in `dst`.
pub fn compress_best(src: &[u8], dst: &mut Vec<u8>) -> Result<(u8, usize)> {
    dst.clear();
    if src.len() <= 12 {
        dst.extend_from_slice(src);
        return Ok((CODEC_RAW, src.len()));
    }
    let mut lz = Vec::new();
    lz4::compress(src, &mut lz)?;
    let mut size = src.len().min(lz.len());
    let mut codec = if size < src.len() {
        CODEC_LZ4
    } else {
        CODEC_RAW
    };
    if size > MIN_BLOCK {
        if encode_candidate(src, dst, size)? < size {
            size = dst.len();
            codec = CODEC_RANS;
        }
        let mut combined = Vec::new();
        if encode_candidate(&lz, &mut combined, size)? < size {
            size = combined.len();
            codec = CODEC_LZ4_RANS;
            std::mem::swap(dst, &mut combined);
        }
        if size > MIN_BLOCK && compress_split(&lz, &mut combined)? < size {
            size = combined.len();
            codec = CODEC_SPLIT_LZ4_RANS;
            std::mem::swap(dst, &mut combined);
        }
    }
    if codec == CODEC_RAW || codec == CODEC_LZ4 {
        dst.clear();
        dst.extend_from_slice(if codec == CODEC_RAW { src } else { &lz });
    }
    Ok((codec, size))
}

fn rans_len(src: &[u8]) -> Result<usize> {
    let mut input = src.get(32..).ok_or(BAD_LENGTH)?;
    Ok(u32::from_le_bytes(wire::take(&mut input)?) as usize)
}

/// Decode one untagged payload using its frame's codec and decoded length.
pub fn decompress_codec(
    codec: u8,
    src: &[u8],
    expected_len: usize,
    dst: &mut Vec<u8>,
) -> Result<usize> {
    if expected_len > u32::MAX as usize {
        return Err(BAD_LENGTH);
    }
    match codec {
        CODEC_RAW => {
            if expected_len != src.len() {
                return Err(BAD_LENGTH);
            }
            dst.clear();
            dst.extend_from_slice(src);
            Ok(expected_len)
        }
        CODEC_LZ4 => {
            lz4::decompress(src, expected_len, dst).map_err(|_| Error::Corrupt("invalid LZ4 block"))
        }
        CODEC_RANS => rans_decompress(src, expected_len, dst),
        CODEC_LZ4_RANS => {
            let len = rans_len(src)?;
            if len > lz4::max_compressed_len(expected_len) || expected_len > len.saturating_mul(255)
            {
                return Err(BAD_LENGTH);
            }
            let mut lz = Vec::new();
            rans_decompress(src, len, &mut lz)?;
            decompress_codec(CODEC_LZ4, &lz, expected_len, dst)
        }
        CODEC_SPLIT_LZ4_RANS => decompress_split(src, expected_len, dst),
        _ => Err(Error::Corrupt("unknown codec")),
    }
}

/// Encode a self-contained blob: one byte of codec ID followed by its payload.
pub fn compress_tagged(src: &[u8], dst: &mut Vec<u8>) -> Result<usize> {
    let (codec, len) = compress_best(src, dst)?;
    dst.insert(0, codec);
    Ok(len + 1)
}

/// Decode a blob produced by [`compress_tagged`].
pub fn decompress_tagged(src: &[u8], expected_len: usize, dst: &mut Vec<u8>) -> Result<usize> {
    let (&codec, payload) = src.split_first().ok_or(Error::Corrupt("missing codec"))?;
    decompress_codec(codec, payload, expected_len, dst)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Prng;

    fn evm_samples(n: usize) -> [(&'static str, Vec<u8>); 3] {
        let mut rng = Prng::from_seed(42);
        let mut contracts = [[0; 20]; 16];
        let mut topics = [[0; 32]; 8];
        let mut hot = [[0; 20]; 256];
        for addr in contracts.iter_mut().chain(&mut hot) {
            rng.fill_bytes(addr);
        }
        for topic in &mut topics {
            rng.fill_bytes(topic);
        }
        let mut receipts = Vec::new();
        let mut storage = Vec::new();
        let mut senders = Vec::new();
        for i in 0..n {
            let addr = &contracts[rng.next_range(16) as usize];
            receipts.extend_from_slice(&[0xf9, 0x01, 0x63, 1]);
            receipts.extend_from_slice(&((i + 1) as u32 * 21_000).to_be_bytes());
            let mut bloom = [0u8; 256];
            for _ in 0..12 {
                bloom[rng.next_range(256) as usize] |= 1 << rng.next_range(8);
            }
            receipts.extend_from_slice(&bloom);
            receipts.extend_from_slice(addr);
            receipts.extend_from_slice(&topics[rng.next_range(8) as usize]);
            let mut log = [0; 32];
            rng.fill_bytes(&mut log[12..]);
            receipts.extend_from_slice(&log);
            receipts.extend_from_slice(&[0; 24]);
            receipts.extend_from_slice(&rng.next_u64().to_be_bytes());

            storage.extend_from_slice(addr);
            let mut slot = [0; 32];
            rng.fill_bytes(&mut slot);
            storage.extend_from_slice(&slot);
            storage.extend_from_slice(&[0; 24]);
            storage.extend_from_slice(&rng.next_u64().to_be_bytes());

            // Log-uniform rank approximates Zipf(1), plus a cold tail.
            if rng.gen_bool_bps(2000) {
                let mut cold = [0; 20];
                rng.fill_bytes(&mut cold);
                senders.extend_from_slice(&cold);
            } else {
                let rank = (257f64.powf(f64::from(rng.next_u32()) / 4294967296.0) as usize) - 1;
                senders.extend_from_slice(&hot[rank]);
            }
        }
        [
            ("receipts", receipts),
            ("storage", storage),
            ("senders", senders),
        ]
    }

    fn round_trip(src: &[u8]) -> Result<u8> {
        let mut dst = vec![0xff; 256];
        let mut rans = vec![0; 32];
        assert_eq!(rans_compress(src, &mut rans)?, rans.len());
        if !src.is_empty() {
            let counts = histogram(src);
            assert!(Model::normalized(&counts, src.len()).lower_bound(&counts) <= rans.len());
        }
        assert_eq!(rans_decompress(&rans, src.len(), &mut dst)?, src.len());
        assert_eq!(dst, src);
        let mut best = vec![1; 1024];
        let (codec, len) = compress_best(src, &mut best)?;
        assert_eq!(len, best.len());
        assert!(len <= src.len());
        assert_eq!(
            decompress_codec(codec, &best, src.len(), &mut dst)?,
            src.len()
        );
        assert_eq!(dst, src);
        let mut tagged = Vec::new();
        assert_eq!(compress_tagged(src, &mut tagged)?, len + 1);
        assert_eq!(tagged[0], codec);
        assert_eq!(&tagged[1..], best);
        assert_eq!(decompress_tagged(&tagged, src.len(), &mut dst)?, src.len());
        assert_eq!(dst, src);
        assert!(matches!(
            decompress_tagged(&tagged, src.len() + 1, &mut dst),
            Err(Error::Corrupt(_))
        ));
        Ok(codec)
    }

    #[test]
    fn tiny_single_symbol_and_uniform() -> Result<()> {
        let mut random = vec![0; 65536];
        Prng::from_seed(88).fill_bytes(&mut random);
        for len in 0..=32 {
            assert_eq!(round_trip(&random[..len])?, CODEC_RAW);
            round_trip(&vec![0; len])?;
        }
        for n in [4096, 16384, 65536] {
            assert_eq!(round_trip(&random[..n])?, CODEC_RAW);
        }
        assert_eq!(round_trip(&[0; 4096])?, CODEC_LZ4);
        assert_eq!(round_trip(&[0xff; 65536])?, CODEC_RANS);
        assert_eq!(rans_compress(&[7; 1024], &mut Vec::new())?, MIN_BLOCK);
        assert!(matches!(
            decompress_tagged(&[], 0, &mut random),
            Err(Error::Corrupt(_))
        ));
        assert!(matches!(
            decompress_tagged(&[99], 0, &mut random),
            Err(Error::Corrupt(_))
        ));
        Ok(())
    }

    fn divergence(src: &[u8]) -> f64 {
        let model = Model::normalized(&histogram(src), src.len());
        let mut counts = [0usize; 256];
        for &byte in src {
            counts[byte as usize] += 1;
        }
        let mut kl = 0.0;
        let mut sum = 0;
        let mut max_gain = 0.0_f64;
        let mut min_loss = f64::INFINITY;
        for (count, f) in counts.into_iter().zip(model.freq) {
            assert_eq!(count == 0, f == 0);
            if count > 0 {
                let p = count as f64 / src.len() as f64;
                let q = f64::from(f) / PROB_SCALE as f64;
                kl += p * (p / q).log2();
                sum += usize::from(f);
                max_gain = max_gain.max(count as f64 * GAIN[f as usize]);
                if f > 1 {
                    min_loss = min_loss.min(count as f64 * GAIN[f as usize - 1]);
                }
            }
        }
        // No one-count transfer could improve expected codelength.
        assert!(max_gain <= min_loss + 1e-10);
        assert_eq!(sum, PROB_SCALE);
        kl
    }

    #[test]
    fn exact_normalization_and_lane_boundaries() -> Result<()> {
        let mut rng = Prng::from_seed(201);
        for n in [255, 256, 257, 4095, 4096, 4097, 4098, 4099, 16_384] {
            for alphabet in [2, 3, 17, 127, 256] {
                let src: Vec<_> = (0..n).map(|_| rng.next_range(alphabet) as u8).collect();
                assert!(divergence(&src) < 0.005);
                round_trip(&src)?;
            }
        }
        // With 255 singletons on a huge block, minimum counts alone
        // consume 255/4096. Test optimality, not a universal KL ceiling.
        let mut sparse = vec![0; 1 << 18];
        sparse.extend(1..=255);
        assert!(divergence(&sparse) > 0.005);
        round_trip(&sparse)?;
        Ok(())
    }

    #[test]
    fn evm_round_trips_and_smallest_payload() -> Result<()> {
        for (_, sample) in evm_samples(1024) {
            for src in [&sample[..4096], &sample[..16384], &sample] {
                assert!(divergence(src) < 0.005);
                let codec = round_trip(src)?;
                let mut lz = Vec::new();
                let mut ans = Vec::new();
                let mut combined = Vec::new();
                let mut split = Vec::new();
                lz4::compress(src, &mut lz)?;
                rans_compress(src, &mut ans)?;
                rans_compress(&lz, &mut combined)?;
                compress_split(&lz, &mut split)?;
                let candidates = [src, &lz, &ans, &combined, &split];
                let best = candidates
                    .iter()
                    .min_by_key(|c| c.len())
                    .ok_or(BAD_LENGTH)?;
                assert_eq!(candidates[codec as usize], *best);
                for (id, payload) in candidates.into_iter().enumerate() {
                    let mut dst = Vec::new();
                    decompress_codec(id as u8, payload, src.len(), &mut dst)?;
                    assert_eq!(dst, src);
                    for bad in [src.len() - 1, src.len() + 1, usize::MAX] {
                        assert!(matches!(
                            decompress_codec(id as u8, payload, bad, &mut dst),
                            Err(Error::Corrupt(_))
                        ));
                    }
                }
                if src.len() >= 16384 {
                    assert_eq!(codec, CODEC_SPLIT_LZ4_RANS);
                    assert!(split.len() * 100 < combined.len() * 97);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn bit_flips_and_all_truncations_are_corrupt() -> Result<()> {
        let src = &evm_samples(16)[0].1[..4096];
        let mut rans = Vec::new();
        let mut lz = Vec::new();
        let mut split = Vec::new();
        rans_compress(src, &mut rans)?;
        lz4::compress(src, &mut lz)?;
        compress_split(&lz, &mut split)?;
        let mut dst = Vec::new();
        for (id, mut bytes) in [(CODEC_RANS, rans), (CODEC_SPLIT_LZ4_RANS, split)] {
            for i in 0..bytes.len() {
                assert!(matches!(
                    decompress_codec(id, &bytes[..i], src.len(), &mut dst),
                    Err(Error::Corrupt(_))
                ));
                for bit in 0..8 {
                    bytes[i] ^= 1 << bit;
                    assert!(matches!(
                        decompress_codec(id, &bytes, src.len(), &mut dst),
                        Err(Error::Corrupt(_))
                    ));
                    bytes[i] ^= 1 << bit;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn malformed_data_even_with_valid_crc() -> Result<()> {
        let src = [0, 1].repeat(512);
        let mut encoded = Vec::new();
        rans_compress(&src, &mut encoded)?;
        let body = checked_body(&encoded)?;
        assert_eq!(&body[36..38], &[128, 16]); // half of the 4096 slots
        let rejects = |mut block: Vec<u8>| {
            wire::finish(&mut block);
            assert!(matches!(
                rans_decompress(&block, src.len(), &mut Vec::new()),
                Err(Error::Corrupt(_))
            ));
        };
        for (index, value) in [(0, 0), (36, 0), (37, 0), (37, 32), (37, 255)] {
            let mut bad = body.to_vec();
            bad[index] = value;
            rejects(bad);
        }
        for x in [0, RANS_L - 1, 1 << 31, u32::MAX] {
            let mut bad = body.to_vec();
            bad[38..42].copy_from_slice(&x.to_le_bytes());
            rejects(bad);
        }
        rejects(body[..body.len() - 1].to_vec());
        rejects([body, &[0]].concat());
        let mut bad = body.to_vec();
        bad[32..36].copy_from_slice(&1023u32.to_le_bytes());
        wire::finish(&mut bad);
        assert_eq!(rans_decompress(&bad, 1023, &mut Vec::new()), Err(BAD_STATE));
        Ok(())
    }

    #[test]
    fn fuzz_checked_parsers() -> Result<()> {
        let mut rng = Prng::from_seed(199);
        let mut dst = Vec::new();
        for _ in 0..2048 {
            let n = rng.next_range(1024) as usize + 1;
            let mut data = vec![0; n];
            rng.fill_bytes(&mut data);
            let mut encoded = Vec::new();
            rans_compress(&data, &mut encoded)?;
            encoded.truncate(encoded.len() - 4);
            let pos = rng.next_range(encoded.len() as u64) as usize;
            encoded[pos] ^= 1 << rng.next_range(8);
            wire::finish(&mut encoded);
            // With the CRC deliberately re-signed some entropy mutations
            // form a different valid stream. Structural errors must not panic.
            match rans_decompress(&encoded, n, &mut dst) {
                Ok(len) => assert_eq!(len, n),
                err => assert!(matches!(err, Err(Error::Corrupt(_)))),
            }
            wire::finish(&mut data);
            let _ = decompress_codec(CODEC_SPLIT_LZ4_RANS, &data, n, &mut dst);
        }
        Ok(())
    }

    #[test]
    #[ignore = "manual throughput measurement"]
    fn benchmark() -> Result<()> {
        use std::hint::black_box;
        use std::time::Instant;
        for (name, sample) in evm_samples(4096) {
            for src in [
                &sample[..4096],
                &sample[..16384],
                &sample[..65536],
                &sample[..],
            ] {
                let mut best = Vec::new();
                let (codec, size) = compress_best(src, &mut best)?;
                let mut lz = Vec::new();
                lz4::compress(src, &mut lz)?;
                let mut rans = Vec::new();
                rans_compress(src, &mut rans)?;
                let combined = rans_compress(&lz, &mut Vec::new())?;
                let three = compress_split(&lz, &mut Vec::new())?;
                let time = |id, bytes: &[u8]| -> Result<f64> {
                    let mut dst = Vec::new();
                    decompress_codec(id, bytes, src.len(), &mut dst)?;
                    assert_eq!(dst, src);
                    let start = Instant::now();
                    let count = (16 * 1024 * 1024 / src.len()).max(10);
                    for _ in 0..count {
                        decompress_codec(id, black_box(bytes), src.len(), &mut dst)?;
                        black_box(&dst);
                    }
                    Ok((src.len() * count) as f64 / start.elapsed().as_secs_f64() / 1e6)
                };
                let mut scratch = Vec::new();
                let count = (4 * 1024 * 1024 / src.len()).max(3);
                let start = Instant::now();
                for _ in 0..count {
                    black_box(compress_best(black_box(src), &mut scratch)?);
                }
                let encode = (count * src.len()) as f64 / start.elapsed().as_secs_f64() / 1e6;
                println!(
                    "{name} {} B: lz={} rans={} combined={combined} split3={three} best={codec} {size} B ({:.2}x) KL={:.6} encode {encode:.1} MB/s, decode {:.1} MB/s, pure rANS {:.1} MB/s",
                    src.len(),
                    lz.len(),
                    rans.len(),
                    src.len() as f64 / size as f64,
                    divergence(src),
                    time(codec, &best)?,
                    time(CODEC_RANS, &rans)?
                );
            }
        }
        Ok(())
    }
}
