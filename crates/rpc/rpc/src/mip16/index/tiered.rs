//! Single-commit `HMAN0002` + `HIST0003` + `LVWL0003` tiered chain index engine.
//!
//! Layout inside `root_dir`:
//!   - `MANIFEST` (`HMAN0002`): single atomic commit root holding `(next_gen, live_gen, seg_gens[])` + CRC32C + `HEND`.
//!   - `seg.<id>.{dir,arena,fuse}` (`HIST0003` + `MIPF0001`): immutable history segments with 128-tx delta-varint chunks,
//!     262,144-bucket 8B slot directory (with Inline1 + Inline2), per-block `traced_bits`, and CRC32C + `HEND` footers.
//!   - `seg.<id>.blk` (`MIPB0001`, optional): companion fixed-width `BlockRef` table (92 B/blk) + CRC32C + `HEND`
//!     for O(1) standalone `block_ref(blk)` without RPC calls.
//!   - `live.<live_gen>.log` (`LVWL0003`): strictly append-only CRC32C-framed block log replayed into pure-RAM
//!     inverted index on open; rotated atomically inside `MANIFEST` on seal and shallow reorg (zero in-place truncate).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::fuse::{Fuse8Shard, NUM_SHARDS, ShardedFuse8};
use super::{BlockRef, TipBlock};
use super::mmap::{
    DirLock, MADV_RANDOM, MADV_SEQUENTIAL, Mmap, advise_dontneed_slice, advise_willneed_slice,
    drop_file_cache, is_page_resident,
};

pub use super::hash::H42_MASK;
pub const MAX_BLOCK_TXS: u32 = (1u32 << 22) - 1;
pub const SUBBLOCK_LEN: usize = 128;

/// `HIST0003` segment capability flags (header bytes `28..32`).
/// `0` (with `HIST_FLAG_HAS_BLK`) = full live-synced segment (positional+compound log keys, full tx keys, `.blk`).
pub const HIST_FLAG_UNTYPED_TOPICS: u32 = 1 << 0;
pub const HIST_FLAG_NO_TX: u32 = 1 << 1;
pub const HIST_FLAG_HAS_BLK: u32 = 1 << 2;
const HIST_KNOWN_FLAGS: u32 = HIST_FLAG_UNTYPED_TOPICS | HIST_FLAG_NO_TX | HIST_FLAG_HAS_BLK;

const HIST_MAGIC: &[u8; 8] = b"HIST0003";
const HIST_HDR_LEN: usize = 112;
const BLK_MAGIC: &[u8; 8] = b"MIPB0001";
const BLK_HDR_LEN: usize = 32;
const BREF_REC_LEN: usize = 92;
const MANIFEST_MAGIC: &[u8; 8] = b"HMAN0002";
const MANIFEST_HDR_LEN: usize = 32;
const MANIFEST_FOOTER_LEN: usize = 8;
const MAX_MANIFEST_SEGMENTS: usize = 65536;
const FOOTER_MAGIC: &[u8; 4] = b"HEND";
const WAL_MAGIC: &[u8; 8] = b"LVWL0003";
const WAL_HEADER_LEN: usize = 16;
const WAL_TAG_BLOCK: u8 = 1;
const WAL_FLAG_TRACED: u8 = 1;
const WAL_BLOCK_HDR_LEN: usize = 112;
pub const MAX_LIVE_SCAN_BLOCKS: u64 = 256;

const INNER_BUCKETS: usize = 1024;
const NUM_BUCKETS: usize = NUM_SHARDS * INNER_BUCKETS; // 262,144

/// Maps a 42-bit key hash to its directory bucket `(outer_shard << 10) | inner_bucket`.
/// Keeping `outer` (the Fuse8 shard index) in the high bits makes every Fuse8 shard a single
/// contiguous 1,024-bucket range, allowing 1-pass streaming merges with O(1) (~10-48 MiB) RAM!
#[inline(always)]
fn bucket_of(h42: u64) -> usize {
    (((h42 & 0xff) << 10) | ((h42 >> 8) & 0x3ff)) as usize
}

/// Exact inverse of `bucket_of`: reconstructs `h42` from directory bucket `b` and 24-bit suffix `hsuf`.
#[inline(always)]
fn h42_of(b: usize, hsuf: u64) -> u64 {
    (hsuf << 18) | (((b as u64) & 0x3ff) << 8) | ((b as u64) >> 10)
}
const VAL40_MASK: u64 = (1u64 << 40) - 1;
const OFF39_MASK: u64 = (1u64 << 39) - 1;
const ARENA_BIT: u64 = 1u64 << 39;
const CHUNKED_BIT: u32 = 1u32 << 31;
const CNT_MASK: u32 = !CHUNKED_BIT;
const CHUNK_BITMAP_BIT: u32 = 1u32 << 31;
const CHUNK_U16_BIT: u32 = 1u32 << 30;
const CHUNK_LAZY_MASK: u32 = CHUNK_BITMAP_BIT | CHUNK_U16_BIT;
const CHUNK_CNT_MASK: u32 = !CHUNK_LAZY_MASK;
const BITMAP_MAX_SPAN: u32 = 2048; // <= 256 bytes bitmap; chosen only when strictly <= varint size!

const TX_IDX_BITS: u32 = 22;
const TX_IDX_MASK: u64 = (1u64 << TX_IDX_BITS) - 1;

pub const DEFAULT_MAX_SEG_BYTES: u64 = 16 << 30; // 16 GiB frozen segment cap (~4-5 segs/year)
pub const DEFAULT_MAX_SEG_TXS: u64 = u32::MAX as u64;
pub const DEFAULT_COMPACT_FANIN: usize = 4;

// --- Optional deterministic failpoints for crash-safety tests ---

#[cfg(test)]
thread_local! {
    static FAILPOINT: std::cell::RefCell<Option<&'static str>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn set_failpoint(fp: Option<&'static str>) {
    FAILPOINT.with(|c| *c.borrow_mut() = fp);
}

#[inline]
fn check_failpoint(name: &str) -> io::Result<()> {
    #[cfg(test)]
    {
        let hit = FAILPOINT.with(|c| {
            let mut b = c.borrow_mut();
            if *b == Some(name) {
                *b = None;
                true
            } else {
                false
            }
        });
        if hit {
            return Err(io::Error::other(format!("injected failpoint: {name}")));
        }
    }
    #[cfg(not(test))]
    let _ = name;
    Ok(())
}

// --- CRC32C (Castagnoli) ---

const CRC_POLY: u32 = 0x82F6_3B78;

const fn make_crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            c = if (c & 1) != 0 {
                (c >> 1) ^ CRC_POLY
            } else {
                c >> 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC_TABLE: [u32; 256] = make_crc_table();

#[inline]
fn crc32c_sw(mut crc: u32, data: &[u8]) -> u32 {
    crc = !crc;
    for &b in data {
        crc = CRC_TABLE[((crc ^ (b as u32)) & 0xff) as usize] ^ (crc >> 8);
    }
    !crc
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.2")]
unsafe fn crc32c_sse42(crc: u32, data: &[u8]) -> u32 {
    use std::arch::x86_64::{_mm_crc32_u8, _mm_crc32_u64};
    let mut c64 = (!crc) as u64;
    let mut i = 0usize;
    let len = data.len();
    while i + 8 <= len {
        let v = unsafe { (data.as_ptr().add(i) as *const u64).read_unaligned() }.to_le();
        c64 = _mm_crc32_u64(c64, v);
        i += 8;
    }
    let mut c = c64 as u32;
    while i < len {
        c = _mm_crc32_u8(c, data[i]);
        i += 1;
    }
    !c
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "crc")]
unsafe fn crc32c_arm(crc: u32, data: &[u8]) -> u32 {
    use std::arch::aarch64::{__crc32cb, __crc32cd};
    let mut c = !crc;
    let mut i = 0usize;
    while i + 8 <= data.len() {
        let v = unsafe { (data.as_ptr().add(i) as *const u64).read_unaligned() }.to_le();
        c = __crc32cd(c, v);
        i += 8;
    }
    while i < data.len() {
        c = __crc32cb(c, data[i]);
        i += 1;
    }
    !c
}

#[inline]
pub fn crc32c_update(crc: u32, data: &[u8]) -> u32 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("sse4.2") {
            return unsafe { crc32c_sse42(crc, data) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        if std::arch::is_aarch64_feature_detected!("crc") {
            return unsafe { crc32c_arm(crc, data) };
        }
    }
    crc32c_sw(crc, data)
}

#[inline]
pub fn crc32c(data: &[u8]) -> u32 {
    crc32c_update(0, data)
}

fn gf2_matrix_times(mat: &[u32; 32], mut vec: u32) -> u32 {
    let mut sum = 0u32;
    let mut idx = 0usize;
    while vec != 0 {
        if (vec & 1) != 0 {
            sum ^= mat[idx];
        }
        vec >>= 1;
        idx += 1;
    }
    sum
}

fn gf2_matrix_square(sq: &mut [u32; 32], mat: &[u32; 32]) {
    for n in 0..32 {
        sq[n] = gf2_matrix_times(mat, mat[n]);
    }
}

/// Combines `crc1 = crc32c(a)` and `crc2 = crc32c(b)` into `crc32c(a || b)` in O(log len2) time.
/// Enables 1-pass streaming `.dir` slot writes with zero in-memory `slots: Vec<u64>` buffer!
pub fn crc32c_combine(mut crc1: u32, crc2: u32, mut len2: u64) -> u32 {
    if len2 == 0 {
        return crc1;
    }
    let mut even = [0u32; 32];
    let mut odd = [0u32; 32];
    odd[0] = CRC_POLY;
    let mut row = 1u32;
    for slot in odd.iter_mut().skip(1) {
        *slot = row;
        row <<= 1;
    }
    gf2_matrix_square(&mut even, &odd);
    gf2_matrix_square(&mut odd, &even);
    loop {
        gf2_matrix_square(&mut even, &odd);
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&even, crc1);
        }
        len2 >>= 1;
        if len2 == 0 {
            break;
        }
        gf2_matrix_square(&mut odd, &even);
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&odd, crc1);
        }
        len2 >>= 1;
        if len2 == 0 {
            break;
        }
    }
    crc1 ^ crc2
}

#[inline]
fn bad(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

#[inline]
fn bad_in(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg.into())
}

#[inline(always)]
fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}

#[inline(always)]
fn rd64(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn verify_footer_crc(data: &[u8], label: &str) -> io::Result<()> {
    verify_tail_crc(data, 0, 0, label)
}

fn verify_tail_crc(data: &[u8], mut crc: u32, pos: usize, label: &str) -> io::Result<()> {
    if data.len() < 8 || &data[data.len() - 4..] != FOOTER_MAGIC {
        return Err(bad(format!("{label}: missing HEND footer")));
    }
    let body_end = data.len() - 8;
    if pos < body_end {
        crc = crc32c_update(crc, &data[pos..body_end]);
    }
    let want = rd32(data, body_end);
    if crc != want {
        return Err(bad(format!(
            "{label}: crc32c mismatch (got {crc:#010x}, want {want:#010x})"
        )));
    }
    Ok(())
}

/// Streaming hardware-accelerated CRC32C + `HEND` verification with O(1) RAM (no mmap VmRSS bloat).
fn verify_file_crc(path: &Path, label: &str) -> io::Result<()> {
    let mut f = File::open(path)?;
    let len = f.metadata()?.len();
    if len < 8 {
        return Err(bad(format!("{label}: truncated (<8B)")));
    }
    let mut buf = vec![0u8; 256 * 1024];
    let mut rem = len - 8;
    let mut crc = 0u32;
    while rem > 0 {
        let want = (rem as usize).min(buf.len());
        f.read_exact(&mut buf[..want])?;
        crc = crc32c_update(crc, &buf[..want]);
        rem -= want as u64;
    }
    let mut footer = [0u8; 8];
    f.read_exact(&mut footer)?;
    if &footer[4..8] != FOOTER_MAGIC {
        return Err(bad(format!("{label}: bad HEND footer")));
    }
    let stored = rd32(&footer, 0);
    if crc != stored {
        return Err(bad(format!(
            "{label}: CRC32C mismatch (got {crc:#010x}, expected {stored:#010x})"
        )));
    }
    Ok(())
}

pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let f = File::open(dir)?;
        let rc = unsafe { libc_fsync(f.as_raw_fd()) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            if !matches!(err.raw_os_error(), Some(22) | Some(45) | Some(95)) {
                return Err(err);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(unix)]
unsafe extern "C" {
    #[link_name = "fsync"]
    fn libc_fsync(fd: i32) -> i32;
}

struct CrcWriter {
    w: BufWriter<File>,
    crc: u32,
}

impl CrcWriter {
    fn create(path: &Path, buf_cap: usize) -> io::Result<Self> {
        let f = File::create(path)?;
        Ok(Self {
            w: BufWriter::with_capacity(buf_cap, f),
            crc: 0,
        })
    }

    #[inline]
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.crc = crc32c_update(self.crc, buf);
        self.w.write_all(buf)
    }

    fn finish(mut self) -> io::Result<()> {
        self.w.write_all(&self.crc.to_le_bytes())?;
        self.w.write_all(FOOTER_MAGIC)?;
        self.w.flush()?;
        self.w.into_inner().map_err(io::Error::from)?.sync_all()
    }
}

/// Streaming `.dir` writer: writes 8-byte slots straight to disk (`1 MiB` buffer, ZERO `Vec<u64>` RAM),
/// then backfills the fixed-size header+buckets prefix and finalizes the whole-file CRC32C via `crc32c_combine`!
struct DirWriter {
    w: BufWriter<File>,
    slots_off: u64,
    tx_cum_off: u64,
    traced_bits_off: u64,
    buckets_off: u64,
    slot_count: u64,
    slots_crc: u32,
}

impl DirWriter {
    fn create(path: &Path, tx_cum_len: usize, traced_bits_len: usize) -> io::Result<Self> {
        let mut f = File::create(path)?;
        let tx_cum_off = HIST_HDR_LEN as u64;
        let traced_bits_off = tx_cum_off + (tx_cum_len * 4) as u64;
        let buckets_off = traced_bits_off + traced_bits_len as u64;
        let slots_off = buckets_off + ((NUM_BUCKETS + 1) * 8) as u64;
        f.seek(SeekFrom::Start(slots_off))?;
        Ok(Self {
            w: BufWriter::with_capacity(1 << 20, f),
            slots_off,
            tx_cum_off,
            traced_bits_off,
            buckets_off,
            slot_count: 0,
            slots_crc: 0,
        })
    }

    #[inline(always)]
    fn slot_count(&self) -> u64 {
        self.slot_count
    }

    #[inline(always)]
    fn push_slot(&mut self, slot: u64) -> io::Result<()> {
        let b = slot.to_le_bytes();
        self.slots_crc = crc32c_update(self.slots_crc, &b);
        self.slot_count += 1;
        self.w.write_all(&b)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        mut self,
        lo_block: u64,
        hi_block: u64,
        flags: u32,
        hi_hash: &[u8; 32],
        tx_cum: &[u32],
        traced_bits: &[u8],
        buckets: &[u64],
    ) -> io::Result<(usize, u64)> {
        self.w.flush()?;
        let mut f = self.w.into_inner().map_err(io::Error::from)?;

        let mut prefix = Vec::with_capacity(self.slots_off as usize);
        prefix.extend_from_slice(HIST_MAGIC);
        prefix.extend_from_slice(&lo_block.to_le_bytes());
        prefix.extend_from_slice(&hi_block.to_le_bytes());
        prefix.extend_from_slice(&tx_cum[tx_cum.len() - 1].to_le_bytes());
        prefix.extend_from_slice(&flags.to_le_bytes());
        prefix.extend_from_slice(&self.slot_count.to_le_bytes());
        prefix.extend_from_slice(&self.tx_cum_off.to_le_bytes());
        prefix.extend_from_slice(&self.buckets_off.to_le_bytes());
        prefix.extend_from_slice(&self.slots_off.to_le_bytes());
        prefix.extend_from_slice(hi_hash);
        prefix.extend_from_slice(&self.traced_bits_off.to_le_bytes());
        prefix.extend_from_slice(&(traced_bits.len() as u64).to_le_bytes());
        for &c in tx_cum {
            prefix.extend_from_slice(&c.to_le_bytes());
        }
        prefix.extend_from_slice(traced_bits);
        for &b in buckets {
            prefix.extend_from_slice(&b.to_le_bytes());
        }
        debug_assert_eq!(prefix.len() as u64, self.slots_off);

        let total_crc = crc32c_combine(crc32c(&prefix), self.slots_crc, self.slot_count * 8);
        f.seek(SeekFrom::Start(0))?;
        f.write_all(&prefix)?;
        f.seek(SeekFrom::Start(self.slots_off + self.slot_count * 8))?;
        f.write_all(&total_crc.to_le_bytes())?;
        f.write_all(FOOTER_MAGIC)?;
        f.sync_all()?;
        Ok((self.slots_off as usize, self.slot_count))
    }
}

// --- Fast LEB128 Varint codec ---

#[inline(always)]
fn put_varint(mut v: u32, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7f) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline(always)]
fn get_varint(buf: &[u8], pos: usize) -> (u32, usize) {
    if pos >= buf.len() {
        return (0, pos);
    }
    let b0 = buf[pos];
    if b0 < 0x80 {
        return (b0 as u32, pos + 1);
    }
    if pos + 1 >= buf.len() {
        return ((b0 & 0x7f) as u32, pos + 1);
    }
    let b1 = buf[pos + 1];
    if b1 < 0x80 {
        return (((b0 & 0x7f) as u32) | ((b1 as u32) << 7), pos + 2);
    }
    get_varint_slow(buf, pos)
}

#[cold]
#[inline(never)]
fn get_varint_slow(buf: &[u8], mut pos: usize) -> (u32, usize) {
    let mut v = 0u32;
    let mut shift = 0u32;
    while pos < buf.len() && shift < 35 {
        let b = buf[pos];
        pos += 1;
        v |= ((b & 0x7f) as u32) << shift;
        if b < 0x80 {
            break;
        }
        shift += 7;
    }
    (v, pos)
}

#[inline(always)]
fn decode_dv_each(cnt: usize, src: &[u8], mut f: impl FnMut(usize, u32)) {
    let mut pos = 0usize;
    let mut prev = 0u32;
    for i in 0..cnt {
        let (d, next) = get_varint(src, pos);
        pos = next;
        let v = if i == 0 { d } else { prev.wrapping_add(d) };
        f(i, v);
        prev = v;
    }
}

#[inline]
fn decode_dv_array(cnt: usize, src: &[u8], out: &mut [u32; SUBBLOCK_LEN]) {
    decode_dv_each(cnt.min(SUBBLOCK_LEN), src, |i, v| out[i] = v);
}

#[inline]
fn flat_first_last(cnt: u32, bytes: &[u8]) -> (u32, u32) {
    let (mut first, mut last) = (0u32, 0u32);
    decode_dv_each(cnt as usize, bytes, |i, v| {
        if i == 0 {
            first = v;
        }
        last = v;
    });
    (first, last)
}

// --- HMAN0002 Manifest ---

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub next_gen: u64,
    pub live_gen: u64,
    pub seg_gens: Vec<u64>,
}

/// Outcome of an atomic `MANIFEST` publication (`write .tmp` -> `fsync` -> `rename` -> `sync_dir`).
/// Forces callers at compile time to distinguish post-rename `sync_dir` failures from pre-rename aborts.
#[must_use]
pub enum ManifestCommit {
    /// `MANIFEST` was written, synced, renamed, and `sync_dir` succeeded.
    Durable,
    /// `MANIFEST` WAS already renamed into place, but `sync_dir` failed — caller MUST NOT delete
    /// new or old referenced files until a subsequent `sync_dir` succeeds.
    RenamedDirDirty(io::Error),
    /// Failed before `rename` — previous `MANIFEST` is untouched and newly staged files may be removed.
    FailedBeforeRename(io::Error),
}

impl Manifest {
    pub fn empty() -> Self {
        Self {
            next_gen: 1,
            live_gen: 0,
            seg_gens: Vec::new(),
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut buf = Vec::with_capacity(
            MANIFEST_HDR_LEN + self.seg_gens.len() * 8 + MANIFEST_FOOTER_LEN,
        );
        buf.extend_from_slice(MANIFEST_MAGIC);
        buf.extend_from_slice(&self.next_gen.to_le_bytes());
        buf.extend_from_slice(&self.live_gen.to_le_bytes());
        buf.extend_from_slice(&(self.seg_gens.len() as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        for &g in &self.seg_gens {
            buf.extend_from_slice(&g.to_le_bytes());
        }
        let c = crc32c(&buf);
        buf.extend_from_slice(&c.to_le_bytes());
        buf.extend_from_slice(FOOTER_MAGIC);
        buf
    }

    pub fn parse(raw: &[u8]) -> io::Result<Self> {
        if raw.len() < MANIFEST_HDR_LEN + MANIFEST_FOOTER_LEN || &raw[0..8] != MANIFEST_MAGIC {
            return Err(bad("MANIFEST: bad HMAN0002 magic"));
        }
        verify_footer_crc(raw, "MANIFEST")?;
        let next_gen = rd64(raw, 8);
        let live_gen = rd64(raw, 16);
        let seg_count = rd32(raw, 24) as usize;
        if seg_count > MAX_MANIFEST_SEGMENTS {
            return Err(bad("MANIFEST: too many segments"));
        }
        if raw.len() != MANIFEST_HDR_LEN + seg_count * 8 + MANIFEST_FOOTER_LEN {
            return Err(bad("MANIFEST: length mismatch"));
        }
        if next_gen == 0 || (live_gen > 0 && live_gen >= next_gen) {
            return Err(bad("MANIFEST: invalid generation counters"));
        }
        let mut seg_gens = Vec::with_capacity(seg_count);
        let mut seen = HashSet::with_capacity(seg_count + 1);
        if live_gen > 0 {
            seen.insert(live_gen);
        }
        for i in 0..seg_count {
            let g = rd64(raw, MANIFEST_HDR_LEN + i * 8);
            if g == 0 || g >= next_gen || !seen.insert(g) {
                return Err(bad(format!("MANIFEST: invalid or duplicate segment id {g}")));
            }
            seg_gens.push(g);
        }
        Ok(Self {
            next_gen,
            live_gen,
            seg_gens,
        })
    }

    pub fn load(dir: &Path) -> io::Result<Option<Self>> {
        let p = dir.join("MANIFEST");
        if !p.try_exists()? {
            return Ok(None);
        }
        let raw = fs::read(&p)?;
        Self::parse(&raw).map(Some)
    }

    /// Atomically publishes `MANIFEST` (write `.tmp` + `sync_all` + `rename` + `sync_dir`).
    /// Requires a `&DirLock` witness so no caller can publish without holding `.lock`.
    pub fn save_atomic(&self, dir: &Path, _lock: &DirLock) -> ManifestCommit {
        let tmp = dir.join("MANIFEST.tmp");
        let dst = dir.join("MANIFEST");
        let data = self.encode();
        let write_res = (|| -> io::Result<()> {
            check_failpoint("manifest.write")?;
            let mut f = File::create(&tmp)?;
            f.write_all(&data)?;
            f.sync_all()?;
            Ok(())
        })();
        if let Err(e) = write_res {
            let _ = fs::remove_file(&tmp);
            return ManifestCommit::FailedBeforeRename(e);
        }
        if let Err(e) = check_failpoint("manifest.rename").and_then(|()| fs::rename(&tmp, &dst)) {
            let _ = fs::remove_file(&tmp);
            return ManifestCommit::FailedBeforeRename(e);
        }
        if let Err(e) = check_failpoint("manifest.syncdir").and_then(|()| sync_dir(dir)) {
            return ManifestCommit::RenamedDirDirty(e);
        }
        ManifestCommit::Durable
    }
}

// --- Immutable HIST0003 Segment (+ optional MIPB0001 BlockRef companion) ---

#[derive(Clone, Copy)]
struct ChunkHdr {
    count: u32,
    first_tx: u32,
    last_tx: u32,
    end_off: u32,
}

#[inline(always)]
fn read_chunk_hdr(hdrs: &[u8], idx: usize) -> ChunkHdr {
    let o = idx * 16;
    ChunkHdr {
        count: rd32(hdrs, o),
        first_tx: rd32(hdrs, o + 4),
        last_tx: rd32(hdrs, o + 8),
        end_off: rd32(hdrs, o + 12),
    }
}

#[inline(always)]
fn push_chunk_hdr(out: &mut Vec<u8>, count: u32, first_tx: u32, last_tx: u32, end_off: u32) {
    out.extend_from_slice(&count.to_le_bytes());
    out.extend_from_slice(&first_tx.to_le_bytes());
    out.extend_from_slice(&last_tx.to_le_bytes());
    out.extend_from_slice(&end_off.to_le_bytes());
}

#[inline]
fn decode_dv_chunk(cnt: usize, first_tx: u32, src: &[u8], out: &mut [u32; SUBBLOCK_LEN]) {
    if cnt == 0 {
        return;
    }
    out[0] = first_tx;
    let mut pos = 0usize;
    let mut prev = first_tx;
    for slot in &mut out[1..cnt] {
        let (d, next) = get_varint(src, pos);
        pos = next;
        prev = prev.wrapping_add(d);
        *slot = prev;
    }
}

#[inline(always)]
fn read_u16_le(pay: &[u8], idx: usize) -> u16 {
    let o = idx << 1;
    u16::from_le_bytes([pay[o], pay[o + 1]])
}

#[inline]
fn decode_chunk_array(ch: ChunkHdr, pay: &[u8], out: &mut [u32; SUBBLOCK_LEN]) -> usize {
    let cnt = ((ch.count & CHUNK_CNT_MASK) as usize).min(SUBBLOCK_LEN);
    if (ch.count & CHUNK_BITMAP_BIT) != 0 {
        let base = ch.first_tx;
        let mut n = 0usize;
        let mut byte_idx = 0usize;
        while byte_idx + 8 <= pay.len() && n < SUBBLOCK_LEN {
            let mut w = u64::from_le_bytes(pay[byte_idx..byte_idx + 8].try_into().unwrap());
            let bit_base = base.wrapping_add((byte_idx as u32) * 8);
            while w != 0 && n < SUBBLOCK_LEN {
                let tz = w.trailing_zeros();
                out[n] = bit_base.wrapping_add(tz);
                n += 1;
                w &= w - 1;
            }
            byte_idx += 8;
        }
        while byte_idx < pay.len() && n < SUBBLOCK_LEN {
            let mut b = pay[byte_idx];
            let bit_base = base.wrapping_add((byte_idx as u32) * 8);
            while b != 0 && n < SUBBLOCK_LEN {
                let tz = b.trailing_zeros();
                out[n] = bit_base.wrapping_add(tz);
                n += 1;
                b &= b - 1;
            }
            byte_idx += 1;
        }
        n
    } else if (ch.count & CHUNK_U16_BIT) != 0 {
        if cnt == 0 {
            return 0;
        }
        out[0] = ch.first_tx;
        let inner = cnt.saturating_sub(2).min(pay.len() >> 1);
        for i in 0..inner {
            out[1 + i] = ch.first_tx.wrapping_add(read_u16_le(pay, i) as u32);
        }
        if cnt >= 2 {
            out[1 + inner] = ch.last_tx;
            2 + inner
        } else {
            1
        }
    } else {
        decode_dv_chunk(cnt, ch.first_tx, pay, out);
        cnt
    }
}

#[inline]
fn encode_chunk_into(
    chunk: &[u32],
    base_pay_off: u32,
    tmp_hdrs: &mut Vec<u8>,
    tmp_pay: &mut Vec<u8>,
) {
    let (first, last) = (chunk[0], chunk[chunk.len() - 1]);
    let span = last - first;
    let start = tmp_pay.len();
    for j in 1..chunk.len() {
        put_varint(chunk[j] - chunk[j - 1], tmp_pay);
    }
    let dv_bytes = tmp_pay.len() - start;
    let mut flags = 0u32;
    if chunk.len() >= 16 && span < BITMAP_MAX_SPAN && ((span as usize) + 1).div_ceil(8) <= dv_bytes
    {
        tmp_pay.truncate(start);
        tmp_pay.resize(start + ((span as usize) + 1).div_ceil(8), 0);
        for &tx in chunk {
            let r = (tx - first) as usize;
            tmp_pay[start + (r >> 3)] |= 1u8 << (r & 7);
        }
        flags = CHUNK_BITMAP_BIT;
    } else if chunk.len() >= 8 && span <= u16::MAX as u32 {
        tmp_pay.truncate(start);
        for &tx in &chunk[1..chunk.len() - 1] {
            tmp_pay.extend_from_slice(&((tx - first) as u16).to_le_bytes());
        }
        flags = CHUNK_U16_BIT;
    }
    push_chunk_hdr(
        tmp_hdrs,
        (chunk.len() as u32) | flags,
        first,
        last,
        base_pay_off + tmp_pay.len() as u32,
    );
}

/// First element `>= target` in a sorted `u16`-offset chunk (zero-decode O(log 128) on mmap).
#[inline]
fn u16_seek_ge(ch: ChunkHdr, pay: &[u8], target: u32) -> Option<u32> {
    if target <= ch.first_tx {
        return Some(ch.first_tx);
    }
    if target > ch.last_tx {
        return None;
    }
    let rel = (target - ch.first_tx) as u16;
    let n = pay.len() >> 1;
    let (mut l, mut r) = (0usize, n);
    while l < r {
        let m = l + ((r - l) >> 1);
        if read_u16_le(pay, m) < rel {
            l = m + 1;
        } else {
            r = m;
        }
    }
    if l < n {
        Some(ch.first_tx + read_u16_le(pay, l) as u32)
    } else {
        Some(ch.last_tx)
    }
}

/// Last element `<= target` in a sorted `u16`-offset chunk (zero-decode O(log 128) on mmap).
#[inline]
fn u16_seek_le(ch: ChunkHdr, pay: &[u8], target: u32) -> Option<u32> {
    if target >= ch.last_tx {
        return Some(ch.last_tx);
    }
    if target < ch.first_tx {
        return None;
    }
    let rel = (target - ch.first_tx) as u16;
    let n = pay.len() >> 1;
    let (mut l, mut r) = (0usize, n);
    while l < r {
        let m = l + ((r - l) >> 1);
        if read_u16_le(pay, m) <= rel {
            l = m + 1;
        } else {
            r = m;
        }
    }
    if l > 0 {
        Some(ch.first_tx + read_u16_le(pay, l - 1) as u32)
    } else {
        Some(ch.first_tx)
    }
}

#[inline]
fn lazy_chunk_seek_ge(ch: ChunkHdr, pay: &[u8], target: u32) -> Option<u32> {
    if (ch.count & CHUNK_BITMAP_BIT) != 0 {
        bitmap_seek_ge(ch.first_tx, pay, target)
    } else {
        u16_seek_ge(ch, pay, target)
    }
}

#[inline]
fn lazy_chunk_seek_le(ch: ChunkHdr, pay: &[u8], target: u32) -> Option<u32> {
    if (ch.count & CHUNK_BITMAP_BIT) != 0 {
        bitmap_seek_le(ch.first_tx, pay, target)
    } else {
        u16_seek_le(ch, pay, target)
    }
}

/// First set bit `>= target` in a bitmap chunk payload (requires `target >= first_tx`).
#[inline]
fn bitmap_seek_ge(first_tx: u32, pay: &[u8], target: u32) -> Option<u32> {
    let rel = (target - first_tx) as usize;
    let mut bi = rel >> 3;
    if bi >= pay.len() {
        return None;
    }
    let b = pay[bi] >> (rel & 7);
    if b != 0 {
        return Some(target + b.trailing_zeros());
    }
    bi += 1;
    while bi + 8 <= pay.len() {
        let w = u64::from_le_bytes(pay[bi..bi + 8].try_into().unwrap());
        if w != 0 {
            return Some(first_tx + (bi as u32) * 8 + w.trailing_zeros());
        }
        bi += 8;
    }
    while bi < pay.len() {
        let b = pay[bi];
        if b != 0 {
            return Some(first_tx + (bi as u32) * 8 + b.trailing_zeros());
        }
        bi += 1;
    }
    None
}

/// Last set bit `<= target` in a bitmap chunk payload (requires `target >= first_tx`).
#[inline]
fn bitmap_seek_le(first_tx: u32, pay: &[u8], target: u32) -> Option<u32> {
    if pay.is_empty() {
        return None;
    }
    let rel = (target - first_tx) as usize;
    let mut bi = (rel >> 3).min(pay.len() - 1);
    let mask = if (rel >> 3) >= pay.len() {
        0xffu8
    } else {
        (1u16 << ((rel & 7) + 1)).wrapping_sub(1) as u8
    };
    let b = pay[bi] & mask;
    if b != 0 {
        return Some(first_tx + (bi as u32) * 8 + (7 - b.leading_zeros()));
    }
    while bi >= 8 {
        bi -= 8;
        let w = u64::from_le_bytes(pay[bi..bi + 8].try_into().unwrap());
        if w != 0 {
            return Some(first_tx + (bi as u32) * 8 + (63 - w.leading_zeros()));
        }
    }
    while bi > 0 {
        bi -= 1;
        let b = pay[bi];
        if b != 0 {
            return Some(first_tx + (bi as u32) * 8 + (7 - b.leading_zeros()));
        }
    }
    None
}

#[inline(always)]
fn chunk_payload<'a>(hdrs: &[u8], payloads: &'a [u8], ci: usize, ch: ChunkHdr) -> &'a [u8] {
    let start = if ci == 0 {
        0usize
    } else {
        read_chunk_hdr(hdrs, ci - 1).end_off as usize
    };
    let end = ch.end_off as usize;
    if start > end || end > payloads.len() {
        return &[];
    }
    &payloads[start..end]
}

#[derive(Clone, Copy)]
pub enum HistSlice<'a> {
    Empty,
    Inline1(u32),
    Inline2(u32, u32),
    Flat {
        cnt: u32,
        bytes: &'a [u8],
    },
    Chunked {
        total_count: u32,
        last_tx: u32,
        n_chunks: usize,
        hdrs: &'a [u8],
        payloads: &'a [u8],
    },
}

impl<'a> HistSlice<'a> {
    #[inline]
    pub fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    #[inline]
    pub fn bounds(&self) -> Option<(u32, u32)> {
        match *self {
            Self::Empty => None,
            Self::Inline1(a) => Some((a, a)),
            Self::Inline2(a, b) => Some((a, b)),
            Self::Flat { cnt, bytes } => {
                if cnt == 0 {
                    None
                } else {
                    Some(flat_first_last(cnt, bytes))
                }
            }
            Self::Chunked {
                n_chunks,
                hdrs,
                last_tx,
                ..
            } => {
                if n_chunks == 0 {
                    None
                } else {
                    Some((read_chunk_hdr(hdrs, 0).first_tx, last_tx))
                }
            }
        }
    }

    /// O(log n_chunks) range-aware posting estimate without decoding any chunk payloads.
    #[inline]
    pub fn est_count_in_range(&self, lo: u32, hi: u32) -> u64 {
        if lo > hi {
            return 0;
        }
        match *self {
            Self::Empty => 0,
            Self::Inline1(a) => u64::from(a >= lo && a <= hi),
            Self::Inline2(a, b) => u64::from(a >= lo && a <= hi) + u64::from(b >= lo && b <= hi),
            Self::Flat { cnt, bytes } => {
                if cnt == 0 {
                    return 0;
                }
                let (first, last_tx) = flat_first_last(cnt, bytes);
                if last_tx < lo || first > hi { 0 } else { cnt as u64 }
            }
            Self::Chunked {
                total_count,
                n_chunks,
                hdrs,
                last_tx,
                ..
            } => {
                if n_chunks == 0 || last_tx < lo {
                    return 0;
                }
                if lo == 0 && hi >= last_tx {
                    return total_count as u64;
                }
                let first_c = if lo == 0 || lo <= read_chunk_hdr(hdrs, 0).first_tx {
                    0
                } else {
                    find_first_chunk_ge(hdrs, n_chunks, lo)
                };
                if first_c >= n_chunks {
                    return 0;
                }
                let last_c = if hi >= last_tx {
                    Some(n_chunks - 1)
                } else {
                    find_last_chunk_le(hdrs, n_chunks, hi)
                };
                match last_c {
                    Some(lc) if lc >= first_c => ((lc - first_c + 1) as u64) * (SUBBLOCK_LEN as u64),
                    _ => 0,
                }
            }
        }
    }

    pub fn iter_range(self, lo: u32, hi: u32, desc: bool) -> HistIter<'a> {
        HistIter::new(self, lo, hi, desc)
    }
}

/// First chunk index `c` whose `last_tx >= target` (or `n_chunks` if none).
#[inline]
fn find_first_chunk_ge(hdrs: &[u8], n_chunks: usize, target: u32) -> usize {
    let mut l = 0usize;
    let mut r = n_chunks;
    while l < r {
        let m = l + ((r - l) >> 1);
        if read_chunk_hdr(hdrs, m).last_tx < target {
            l = m + 1;
        } else {
            r = m;
        }
    }
    l
}

/// Last chunk index `c` whose `first_tx <= target` (or `None` if all `first_tx > target`).
#[inline]
fn find_last_chunk_le(hdrs: &[u8], n_chunks: usize, target: u32) -> Option<usize> {
    let mut l = 0usize;
    let mut r = n_chunks;
    while l < r {
        let m = l + ((r - l) >> 1);
        if read_chunk_hdr(hdrs, m).first_tx <= target {
            l = m + 1;
        } else {
            r = m;
        }
    }
    if l == 0 { None } else { Some(l - 1) }
}

// --- Lazy Chunk-Seeking Iterator (Zero Heap Allocation) ---

pub struct HistIter<'a> {
    buf: [u32; SUBBLOCK_LEN],
    pos: usize,
    end: usize,
    desc: bool,
    lo: u32,
    hi: u32,
    // Chunked continuation state (unused when n_chunks == 0)
    hdrs: &'a [u8],
    payloads: &'a [u8],
    n_chunks: usize,
    cur_chunk: usize,
    min_chunk: usize,
    max_chunk: usize,
    cur_ch: ChunkHdr,
    chunk_loaded: bool,
    lazy_val: u32,
    exhausted: bool,
}

const ZERO_CH: ChunkHdr = ChunkHdr {
    count: 0,
    first_tx: 0,
    last_tx: 0,
    end_off: 0,
};

impl<'a> HistIter<'a> {
    pub fn empty(desc: bool) -> Self {
        Self {
            buf: [0u32; SUBBLOCK_LEN],
            pos: 0,
            end: 0,
            desc,
            lo: 1,
            hi: 0,
            hdrs: &[],
            payloads: &[],
            n_chunks: 0,
            cur_chunk: 0,
            min_chunk: 0,
            max_chunk: 0,
            cur_ch: ZERO_CH,
            chunk_loaded: true,
            lazy_val: 0,
            exhausted: true,
        }
    }

    #[inline]
    fn from_buf(buf: [u32; SUBBLOCK_LEN], pos: usize, end: usize, desc: bool, lo: u32, hi: u32) -> Self {
        let mut it = Self::empty(desc);
        it.buf = buf;
        it.pos = pos;
        it.end = end;
        it.lo = lo;
        it.hi = hi;
        it.exhausted = pos >= end;
        it
    }

    pub fn new(slice: HistSlice<'a>, lo: u32, hi: u32, desc: bool) -> Self {
        if lo > hi {
            return Self::empty(desc);
        }
        let mut buf = [0u32; SUBBLOCK_LEN];
        let n = match slice {
            HistSlice::Empty => return Self::empty(desc),
            HistSlice::Inline1(a) => {
                buf[0] = a;
                1
            }
            HistSlice::Inline2(a, b) => {
                buf[0] = a;
                buf[1] = b;
                2
            }
            HistSlice::Flat { cnt, bytes } => {
                if cnt == 0 || get_varint(bytes, 0).0 > hi {
                    return Self::empty(desc);
                }
                let n = cnt as usize;
                decode_dv_array(n, bytes, &mut buf);
                n
            }
            HistSlice::Chunked { n_chunks, hdrs, payloads, last_tx, .. } => {
                if n_chunks == 0 || last_tx < lo {
                    return Self::empty(desc);
                }
                let min_c = if lo == 0 || read_chunk_hdr(hdrs, 0).last_tx >= lo {
                    0
                } else {
                    find_first_chunk_ge(hdrs, n_chunks, lo)
                };
                if min_c >= n_chunks {
                    return Self::empty(desc);
                }
                let max_c = if hi >= last_tx {
                    n_chunks - 1
                } else {
                    match find_last_chunk_le(hdrs, n_chunks, hi) {
                        Some(c) => c,
                        None => return Self::empty(desc),
                    }
                };
                if min_c > max_c {
                    return Self::empty(desc);
                }
                let start_c = if desc { max_c } else { min_c };
                let mut it = Self::empty(desc);
                it.lo = lo;
                it.hi = hi;
                it.hdrs = hdrs;
                it.payloads = payloads;
                it.n_chunks = n_chunks;
                it.min_chunk = min_c;
                it.max_chunk = max_c;
                it.chunk_loaded = false;
                it.exhausted = false;
                it.point_chunk(start_c);
                return it;
            }
        };
        if buf[n - 1] < lo || buf[0] > hi {
            return Self::empty(desc);
        }
        let s = buf[..n].partition_point(|&v| v < lo);
        let e = buf[..n].partition_point(|&v| v <= hi);
        if s >= e { Self::empty(desc) } else { Self::from_buf(buf, s, e, desc, lo, hi) }
    }

    /// Points at chunk `ci` lazily (reading only its 16-byte header) whenever unclipped by `[lo, hi]`.
    #[inline]
    fn point_chunk(&mut self, ci: usize) {
        self.cur_chunk = ci;
        let ch = read_chunk_hdr(self.hdrs, ci);
        self.cur_ch = ch;
        if ch.first_tx >= self.lo && ch.last_tx <= self.hi {
            self.chunk_loaded = false;
            self.lazy_val = if self.desc { ch.last_tx } else { ch.first_tx };
        } else {
            self.materialize_chunk();
        }
    }

    #[inline]
    fn load_current_chunk(&mut self) -> bool {
        let ch = self.cur_ch;
        let pay = chunk_payload(self.hdrs, self.payloads, self.cur_chunk, ch);
        let cnt = decode_chunk_array(ch, pay, &mut self.buf);
        let s = if ch.first_tx < self.lo {
            self.buf[..cnt].partition_point(|&v| v < self.lo)
        } else {
            0
        };
        let e = if ch.last_tx > self.hi {
            self.buf[..cnt].partition_point(|&v| v <= self.hi)
        } else {
            cnt
        };
        self.pos = s;
        self.end = e;
        self.chunk_loaded = true;
        s < e
    }

    #[inline]
    fn materialize_chunk(&mut self) {
        if !self.load_current_chunk() {
            self.advance_chunk();
        }
    }

    #[inline]
    fn advance_chunk(&mut self) {
        if self.n_chunks == 0 {
            self.exhausted = true;
            return;
        }
        loop {
            if self.desc {
                if self.cur_chunk <= self.min_chunk {
                    self.exhausted = true;
                    return;
                }
                self.cur_chunk -= 1;
            } else {
                if self.cur_chunk >= self.max_chunk {
                    self.exhausted = true;
                    return;
                }
                self.cur_chunk += 1;
            }
            let ch = read_chunk_hdr(self.hdrs, self.cur_chunk);
            self.cur_ch = ch;
            if ch.first_tx >= self.lo && ch.last_tx <= self.hi {
                self.chunk_loaded = false;
                self.lazy_val = if self.desc { ch.last_tx } else { ch.first_tx };
                return;
            }
            if self.load_current_chunk() {
                return;
            }
        }
    }

    /// Returns `(first_tx, last_tx, remaining_in_chunk, chunk_id)` of the currently active chunk/flat buffer
    /// so `HistClauseCursor` can batch-prefetch matching pages in secondary `Chunked` clauses via `MADV_WILLNEED`!
    #[inline]
    fn current_batch_span(&self) -> Option<(u32, u32, usize, usize)> {
        if self.exhausted {
            return None;
        }
        if !self.chunk_loaded {
            let ch = self.cur_ch;
            let cnt = (ch.count & CHUNK_CNT_MASK) as usize;
            Some((ch.first_tx, ch.last_tx, cnt, self.cur_chunk + 1))
        } else if self.pos < self.end {
            Some((
                self.buf[self.pos],
                self.buf[self.end - 1],
                self.end - self.pos,
                if self.n_chunks == 0 { 0 } else { self.cur_chunk + 1 },
            ))
        } else {
            None
        }
    }

    /// Prefetch headers & payloads of this `Chunked` iterator spanning `[lo_t..=hi_t]` via `MADV_WILLNEED`
    /// ONLY when the target page is actually cold (`!is_page_resident`) and the query spans >= 4 chunks.
    /// Returns `true` if the probed page was already resident in RAM (caller can skip further probes).
    #[inline]
    fn prefetch_span(&self, lo_t: u32, hi_t: u32, est_probes: usize) -> bool {
        if self.n_chunks < 8 || self.exhausted || lo_t > hi_t || est_probes < 8 {
            return false;
        }
        let c_lo = if lo_t <= read_chunk_hdr(self.hdrs, self.min_chunk).last_tx {
            self.min_chunk
        } else {
            find_first_chunk_ge(self.hdrs, self.n_chunks, lo_t)
                .clamp(self.min_chunk, self.max_chunk)
        };
        let c_hi = if hi_t >= read_chunk_hdr(self.hdrs, self.max_chunk).first_tx {
            self.max_chunk
        } else {
            find_last_chunk_le(self.hdrs, self.n_chunks, hi_t)
                .unwrap_or(self.min_chunk)
                .clamp(self.min_chunk, self.max_chunk)
        };
        if c_hi < c_lo + 4 {
            return false;
        }
        let p_start = if c_lo == 0 {
            0usize
        } else {
            read_chunk_hdr(self.hdrs, c_lo - 1).end_off as usize
        };
        let p_end = read_chunk_hdr(self.hdrs, c_hi).end_off as usize;
        let span_bytes = p_end.saturating_sub(p_start);
        if span_bytes < 16384 || span_bytes > (8 << 20) {
            return false;
        }
        if est_probes < 16 && span_bytes > est_probes * 16384 {
            return false;
        }
        // Probe 1 page at the FAR end of this span (p_start on DESC, p_end on ASC) so an
        // adjacent page faulted in by the previous driver chunk never falsely marks the segment hot!
        let probe = if self.desc {
            p_start
        } else {
            p_end.saturating_sub(4096).max(p_start)
        };
        if is_page_resident(&self.payloads[probe..p_end]) {
            return true;
        }
        let h_start = c_lo * 16;
        let h_end = (c_hi + 1) * 16;
        if h_end - h_start >= 8192 {
            advise_willneed_slice(&self.hdrs[h_start..h_end]);
        }
        // Linux madvise(MADV_WILLNEED) queues readahead ascending; for DESC scans, issue reverse
        // 256 KiB stripes so the highest-offset tail pages hit NVMe first!
        if self.desc && span_bytes > 262_144 {
            let mut end = p_end;
            while end > p_start {
                let start = end.saturating_sub(262_144).max(p_start);
                advise_willneed_slice(&self.payloads[start..end]);
                end = start;
            }
        } else {
            advise_willneed_slice(&self.payloads[p_start..p_end]);
        }
        false
    }

    #[inline(always)]
    pub fn curr(&self) -> Option<u32> {
        if self.exhausted {
            None
        } else if !self.chunk_loaded {
            Some(self.lazy_val)
        } else if self.pos >= self.end {
            None
        } else if self.desc {
            Some(self.buf[self.end - 1])
        } else {
            Some(self.buf[self.pos])
        }
    }

    #[inline(always)]
    pub fn advance(&mut self) -> Option<u32> {
        if self.exhausted {
            return None;
        }
        if !self.chunk_loaded {
            let ch = self.cur_ch;
            if (ch.count & CHUNK_BITMAP_BIT) != 0 {
                let pay = chunk_payload(self.hdrs, self.payloads, self.cur_chunk, ch);
                let next_v = if !self.desc {
                    (self.lazy_val < ch.last_tx)
                        .then(|| bitmap_seek_ge(ch.first_tx, pay, self.lazy_val + 1))
                        .flatten()
                } else {
                    (self.lazy_val > ch.first_tx)
                        .then(|| bitmap_seek_le(ch.first_tx, pay, self.lazy_val - 1))
                        .flatten()
                };
                if let Some(nv) = next_v {
                    self.lazy_val = nv;
                    return Some(nv);
                }
                self.advance_chunk();
                return self.curr();
            }
            // Lazy U16 or varint chunk (at endpoint OR mid-chunk after seek): materialize & step strictly past `was`.
            let was = self.lazy_val;
            self.materialize_chunk();
            if self.exhausted {
                return None;
            }
            if !self.desc {
                let rel = self.buf[self.pos..self.end].partition_point(|&v| v <= was);
                self.pos += rel;
            } else {
                let rel = self.buf[self.pos..self.end].partition_point(|&v| v < was);
                self.end = self.pos + rel;
            }
            if self.pos >= self.end {
                self.advance_chunk();
            }
            return self.curr();
        }
        if self.pos >= self.end {
            return None;
        }
        if self.desc {
            self.end -= 1;
        } else {
            self.pos += 1;
        }
        if self.pos >= self.end {
            self.advance_chunk();
        }
        self.curr()
    }

    #[inline(always)]
    fn seek_in_loaded_buf(&mut self, target: u32) -> Option<u32> {
        if !self.desc {
            self.pos += self.buf[self.pos..self.end].partition_point(|&v| v < target);
        } else {
            self.end = self.pos + self.buf[self.pos..self.end].partition_point(|&v| v <= target);
        }
        if self.pos >= self.end {
            self.advance_chunk();
        }
        self.curr()
    }

    #[inline(always)]
    fn seek_in_current_chunk(&mut self, target: u32) -> Option<u32> {
        if !self.chunk_loaded {
            let ch = self.cur_ch;
            if (!self.desc && target <= ch.first_tx) || (self.desc && target >= ch.last_tx) {
                self.lazy_val = if self.desc { ch.last_tx } else { ch.first_tx };
                return Some(self.lazy_val);
            }
            if (ch.count & CHUNK_LAZY_MASK) != 0 {
                let pay = chunk_payload(self.hdrs, self.payloads, self.cur_chunk, ch);
                let hit = if self.desc {
                    lazy_chunk_seek_le(ch, pay, target)
                } else {
                    lazy_chunk_seek_ge(ch, pay, target)
                };
                if let Some(v) = hit {
                    self.lazy_val = v;
                    return Some(v);
                }
                self.advance_chunk();
                return self.curr();
            }
            self.materialize_chunk();
            if self.exhausted {
                return None;
            }
        }
        self.seek_in_loaded_buf(target)
    }

    /// Seek forward in iteration order:
    /// - ASC (`!desc`): advances to first element `>= target`.
    /// - DESC (`desc`): advances to first element `<= target`.
    /// Uses exponential (galloping) search over 16B chunk headers + zero-decode bitmap/U16 seeks.
    #[inline]
    pub fn seek(&mut self, target: u32) -> Option<u32> {
        let cur = self.curr()?;
        if (!self.desc && cur >= target) || (self.desc && cur <= target) {
            return Some(cur);
        }
        let in_cur = if !self.chunk_loaded {
            if self.desc {
                target >= self.cur_ch.first_tx
            } else {
                target <= self.cur_ch.last_tx
            }
        } else if self.desc {
            target >= self.buf[self.pos]
        } else {
            target <= self.buf[self.end - 1]
        };
        if in_cur {
            return self.seek_in_current_chunk(target);
        }
        if self.n_chunks == 0
            || (!self.desc && self.cur_chunk >= self.max_chunk)
            || (self.desc && self.cur_chunk <= self.min_chunk)
        {
            self.exhausted = true;
            return None;
        }
        let target_chunk = if !self.desc {
            let c = gallop_first_false(self.cur_chunk + 1, self.max_chunk + 1, |m| {
                read_chunk_hdr(self.hdrs, m).last_tx < target
            });
            if c > self.max_chunk {
                self.exhausted = true;
                return None;
            }
            c
        } else {
            let Some(c) = gallop_last_false(self.min_chunk, self.cur_chunk, |m| {
                read_chunk_hdr(self.hdrs, m).first_tx > target
            }) else {
                self.exhausted = true;
                return None;
            };
            c
        };
        self.point_chunk(target_chunk);
        if self.exhausted {
            return None;
        }
        self.seek_in_current_chunk(target)
    }
}

impl Iterator for HistIter<'_> {
    type Item = u32;
    #[inline]
    fn next(&mut self) -> Option<u32> {
        let v = self.curr()?;
        self.advance();
        Some(v)
    }
}

/// First index in `start..end` where `is_before(idx)` is false (exponential gallop + binary search).
#[inline(always)]
fn gallop_first_false(start: usize, end: usize, mut is_before: impl FnMut(usize) -> bool) -> usize {
    if start >= end || !is_before(start) {
        return start;
    }
    let mut lo = start;
    let mut step = 1usize;
    loop {
        let probe = lo.saturating_add(step);
        if probe >= end || !is_before(probe) {
            break;
        }
        lo = probe;
        step <<= 1;
    }
    let mut hi = lo.saturating_add(step).saturating_add(1).min(end);
    lo += 1;
    while lo < hi {
        let m = lo + ((hi - lo) >> 1);
        if is_before(m) {
            lo = m + 1;
        } else {
            hi = m;
        }
    }
    lo
}

/// Last index in `lo_min..cur` where `is_after(idx)` is false, or `None` if all are after.
#[inline(always)]
fn gallop_last_false(lo_min: usize, cur: usize, mut is_after: impl FnMut(usize) -> bool) -> Option<usize> {
    if cur <= lo_min {
        return None;
    }
    let mut hi = cur;
    let mut probe = cur - 1;
    let mut step = 1usize;
    while is_after(probe) {
        hi = probe;
        if probe <= lo_min {
            return None;
        }
        probe = probe.saturating_sub(step).max(lo_min);
        step <<= 1;
    }
    let mut lo = probe;
    while lo < hi {
        let m = lo + ((hi - lo) >> 1);
        if !is_after(m) {
            lo = m + 1;
        } else {
            hi = m;
        }
    }
    (lo > lo_min).then_some(lo - 1)
}

/// Generic seekable posting cursor (shared by `HistIter` on disk and `LiveSliceIter` in RAM).
trait SeekCursor {
    type Item: Copy + Ord;
    fn curr(&self) -> Option<Self::Item>;
    fn advance(&mut self) -> Option<Self::Item>;
    fn seek(&mut self, target: Self::Item) -> Option<Self::Item>;
    #[inline]
    fn batch_span(&self) -> Option<(u32, u32, usize, usize)> {
        None
    }
    #[inline]
    fn prefetch_span(&self, _lo_t: u32, _hi_t: u32, _est_probes: usize) -> bool {
        true
    }
}

/// Generic seekable OR-clause cursor (single-stream fast path + multi-stream dedup merge).
enum OrCursor<I: SeekCursor> {
    Single(Box<I>),
    Multi {
        iters: Vec<I>,
        desc: bool,
        cur: Option<I::Item>,
    },
}

impl<I: SeekCursor> OrCursor<I> {
    fn new(mut iters: Vec<I>, desc: bool) -> Option<Self> {
        match iters.len() {
            0 => None,
            1 => Some(Self::Single(Box::new(iters.pop().unwrap()))),
            _ => {
                let cur = Self::pick_best(&iters, desc);
                Some(Self::Multi { iters, desc, cur })
            }
        }
    }

    #[inline]
    fn pick_best(iters: &[I], desc: bool) -> Option<I::Item> {
        let mut best: Option<I::Item> = None;
        for it in iters {
            if let Some(v) = it.curr() {
                best = Some(match best {
                    None => v,
                    Some(b) => if desc { b.max(v) } else { b.min(v) },
                });
            }
        }
        best
    }

    #[inline]
    fn batch_span(&self) -> Option<(u32, u32, usize, usize)> {
        match self {
            Self::Single(it) => it.batch_span(),
            Self::Multi { .. } => None,
        }
    }

    #[inline]
    fn prefetch_span(&self, lo_t: u32, hi_t: u32, est_probes: usize) -> bool {
        match self {
            Self::Single(it) => it.prefetch_span(lo_t, hi_t, est_probes),
            Self::Multi { iters, .. } => iters
                .iter()
                .fold(true, |acc, it| acc & it.prefetch_span(lo_t, hi_t, est_probes)),
        }
    }

    #[inline]
    fn curr(&self) -> Option<I::Item> {
        match self {
            Self::Single(it) => it.curr(),
            Self::Multi { cur, .. } => *cur,
        }
    }

    #[inline]
    fn advance(&mut self) -> Option<I::Item> {
        match self {
            Self::Single(it) => it.advance(),
            Self::Multi { iters, desc, cur } => {
                let prev = (*cur)?;
                for it in iters.iter_mut() {
                    if it.curr() == Some(prev) {
                        it.advance();
                    }
                }
                *cur = Self::pick_best(iters, *desc);
                *cur
            }
        }
    }

    #[inline]
    fn seek(&mut self, target: I::Item) -> Option<I::Item> {
        match self {
            Self::Single(it) => it.seek(target),
            Self::Multi { iters, desc, cur } => {
                let c = (*cur)?;
                if (!*desc && c >= target) || (*desc && c <= target) {
                    return Some(c);
                }
                let mut best: Option<I::Item> = None;
                for it in iters.iter_mut() {
                    if let Some(v) = it.seek(target) {
                        best = Some(match best {
                            None => v,
                            Some(b) => if *desc { b.max(v) } else { b.min(v) },
                        });
                    }
                }
                *cur = best;
                best
            }
        }
    }
}

/// Generic leapfrog CNF (`AND` of `OR`) intersection cursor shared by disk segments and live RAM.
struct AndCursor<I: SeekCursor> {
    clauses: Vec<OrCursor<I>>,
    last_prefetch_chunk: usize,
    prefetch_hot: bool,
    done: bool,
}

impl<I: SeekCursor> AndCursor<I> {
    fn empty() -> Self {
        Self {
            clauses: Vec::new(),
            last_prefetch_chunk: usize::MAX,
            prefetch_hot: true,
            done: true,
        }
    }

    fn from_clauses(clauses: Vec<OrCursor<I>>, enable_prefetch: bool) -> Self {
        if clauses.is_empty() {
            return Self::empty();
        }
        let mut c = Self {
            prefetch_hot: !enable_prefetch || clauses.len() < 2,
            clauses,
            last_prefetch_chunk: usize::MAX,
            done: false,
        };
        c.maybe_prefetch();
        c
    }

    #[inline]
    fn maybe_prefetch(&mut self) {
        if self.prefetch_hot || self.clauses.len() < 2 {
            return;
        }
        if let Some((lo_t, hi_t, cnt, cid)) = self.clauses[0].batch_span()
            && cid != self.last_prefetch_chunk
        {
            self.last_prefetch_chunk = cid;
            if self.clauses[1..]
                .iter()
                .fold(true, |acc, cl| acc & cl.prefetch_span(lo_t, hi_t, cnt))
            {
                self.prefetch_hot = true;
            }
        }
    }

    #[inline]
    fn next_item(&mut self) -> Option<I::Item> {
        if self.done || self.clauses.is_empty() {
            return None;
        }
        if self.clauses.len() == 1 {
            let v = self.clauses[0].curr()?;
            if self.clauses[0].advance().is_none() {
                self.done = true;
            }
            return Some(v);
        }
        self.maybe_prefetch();
        let Some(mut target) = self.clauses[0].curr() else {
            self.done = true;
            return None;
        };
        let k = self.clauses.len();
        let (mut i, mut matched) = (1usize, 1usize);
        loop {
            match self.clauses[i].seek(target) {
                None => {
                    self.done = true;
                    return None;
                }
                Some(v) if v == target => {
                    matched += 1;
                    if matched == k {
                        if self.clauses[0].advance().is_none() {
                            self.done = true;
                        }
                        return Some(target);
                    }
                }
                Some(v) => {
                    target = v;
                    matched = 1;
                    if i == 0 {
                        self.maybe_prefetch();
                    }
                }
            }
            i = if i + 1 == k { 0 } else { i + 1 };
        }
    }
}

impl<'a> SeekCursor for HistIter<'a> {
    type Item = u32;
    #[inline(always)]
    fn curr(&self) -> Option<u32> {
        HistIter::curr(self)
    }
    #[inline(always)]
    fn advance(&mut self) -> Option<u32> {
        HistIter::advance(self)
    }
    #[inline]
    fn seek(&mut self, target: u32) -> Option<u32> {
        HistIter::seek(self, target)
    }
    #[inline]
    fn batch_span(&self) -> Option<(u32, u32, usize, usize)> {
        self.current_batch_span()
    }
    #[inline]
    fn prefetch_span(&self, lo_t: u32, hi_t: u32, est_probes: usize) -> bool {
        HistIter::prefetch_span(self, lo_t, hi_t, est_probes)
    }
}

/// Leapfrog / galloping CNF clause cursor (`AND` of `OR` clauses) over a `HistorySegment`.
pub struct HistClauseCursor<'a>(AndCursor<HistIter<'a>>);

impl<'a> HistClauseCursor<'a> {
    pub fn empty(_desc: bool) -> Self {
        Self(AndCursor::empty())
    }

    pub fn new(
        mut raw_clauses: Vec<Vec<HistSlice<'a>>>,
        mut lo: u32,
        mut hi: u32,
        desc: bool,
    ) -> Self {
        if raw_clauses.is_empty() || lo > hi {
            return Self::empty(desc);
        }
        let mk_or = |slices: Vec<HistSlice<'a>>, lo: u32, hi: u32| -> Option<OrCursor<HistIter<'a>>> {
            let iters: Vec<_> = slices
                .into_iter()
                .filter_map(|s| {
                    let it = s.iter_range(lo, hi, desc);
                    it.curr().is_some().then_some(it)
                })
                .collect();
            OrCursor::new(iters, desc)
        };
        if raw_clauses.len() == 1 {
            return match mk_or(raw_clauses.pop().unwrap(), lo, hi) {
                Some(it) => Self(AndCursor::from_clauses(vec![it], false)),
                None => Self::empty(desc),
            };
        }
        // Pass 1: tighten [lo, hi] across clauses using O(1) bounds().
        let mut nonempty: Vec<Vec<HistSlice<'a>>> = Vec::with_capacity(raw_clauses.len());
        for cl in raw_clauses {
            let (mut cl_lo, mut cl_hi) = (u32::MAX, 0u32);
            let mut kept = Vec::with_capacity(cl.len());
            for s in cl {
                if let Some((a, b)) = s.bounds()
                    && b >= lo
                    && a <= hi
                {
                    cl_lo = cl_lo.min(a);
                    cl_hi = cl_hi.max(b);
                    kept.push(s);
                }
            }
            if kept.is_empty() {
                return Self::empty(desc);
            }
            lo = lo.max(cl_lo);
            hi = hi.min(cl_hi);
            if lo > hi {
                return Self::empty(desc);
            }
            nonempty.push(kept);
        }
        // Pass 2: rank clauses by range-aware posting estimate ascending (rarest drives!).
        let mut scored: Vec<(u64, Vec<HistSlice<'a>>)> = Vec::with_capacity(nonempty.len());
        for mut cl in nonempty {
            cl.retain(|s| s.bounds().is_some_and(|(a, b)| b >= lo && a <= hi));
            let est: u64 = cl.iter().map(|s| s.est_count_in_range(lo, hi)).sum();
            if est == 0 {
                return Self::empty(desc);
            }
            scored.push((est, cl));
        }
        scored.sort_by_key(|(est, _)| *est);
        let mut clauses = Vec::with_capacity(scored.len());
        for (_, cl) in scored {
            let Some(it) = mk_or(cl, lo, hi) else {
                return Self::empty(desc);
            };
            clauses.push(it);
        }
        Self(AndCursor::from_clauses(clauses, true))
    }
}

impl Iterator for HistClauseCursor<'_> {
    type Item = u32;
    #[inline]
    fn next(&mut self) -> Option<u32> {
        self.0.next_item()
    }
}

/// 1-pass streaming Binary Fuse8 writer: batches 4 contiguous outer shards at a time (`~10-48 MiB`
/// peak RAM even on a 16 GiB merge), builds them in parallel on 4 worker threads, writes them in
/// order to `.fuse.tmp`, and frees their key buffers immediately — ZERO `.dir.tmp` re-reads!
struct StreamingFuseWriter {
    fw: CrcWriter,
    pending: Vec<(usize, Vec<u64>)>,
}

impl StreamingFuseWriter {
    fn create(path: &Path) -> io::Result<Self> {
        let mut fw = CrcWriter::create(path, 256 * 1024)?;
        let mut fhdr = [0u8; 16];
        fhdr[0..8].copy_from_slice(b"MIPF0001");
        fhdr[8..12].copy_from_slice(&(NUM_SHARDS as u32).to_le_bytes());
        fw.write_all(&fhdr)?;
        Ok(Self {
            fw,
            pending: Vec::with_capacity(4),
        })
    }

    fn push_shard(&mut self, outer: usize, keys: Vec<u64>) -> io::Result<()> {
        self.pending.push((outer, keys));
        if self.pending.len() >= 4 {
            self.flush_batch()?;
        }
        Ok(())
    }

    fn flush_batch(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        let total_keys: usize = batch.iter().map(|(_, k)| k.len()).sum();
        if batch.len() == 1 || total_keys < 4_096 {
            for (outer, keys) in batch {
                let shard = Fuse8Shard::build(&keys, outer as u64 + 1);
                let mut buf = Vec::with_capacity(20 + shard.fp.len());
                shard.write_to(&mut buf)?;
                self.fw.write_all(&buf)?;
            }
            return Ok(());
        }
        let bufs: Vec<Vec<u8>> = std::thread::scope(|s| {
            let handles: Vec<_> = batch
                .iter()
                .map(|(outer, keys)| {
                    let seed = *outer as u64 + 1;
                    s.spawn(move || {
                        let shard = Fuse8Shard::build(keys, seed);
                        let mut buf = Vec::with_capacity(20 + shard.fp.len());
                        shard.write_to(&mut buf).unwrap();
                        buf
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for buf in bufs {
            self.fw.write_all(&buf)?;
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        self.flush_batch()?;
        self.fw.finish()
    }
}

#[inline]
fn decode_val40_from(a: &[u8], val40: u64) -> HistSlice<'_> {
    if (val40 & ARENA_BIT) == 0 {
        let tx0 = val40 as u32;
        let d7 = ((val40 >> 32) & 0x7f) as u32;
        if d7 == 0 {
            HistSlice::Inline1(tx0)
        } else {
            HistSlice::Inline2(tx0, tx0.wrapping_add(d7))
        }
    } else {
        let off = (val40 & OFF39_MASK) as usize;
        if off + 4 > a.len() {
            return HistSlice::Empty;
        }
        let w0 = rd32(a, off);
        if (w0 & CHUNKED_BIT) == 0 {
            let (cnt, blen) = (w0 & 0xffff, (w0 >> 16) as usize);
            if cnt == 0 || cnt as usize > SUBBLOCK_LEN || off + 4 + blen > a.len() {
                return HistSlice::Empty;
            }
            HistSlice::Flat {
                cnt,
                bytes: &a[off + 4..off + 4 + blen],
            }
        } else {
            if off + 12 > a.len() {
                return HistSlice::Empty;
            }
            let (last_tx, n_chunks) = (rd32(a, off + 4), rd32(a, off + 8) as usize);
            let hdrs_start = off + 12;
            let hdrs_end = hdrs_start + n_chunks * 16;
            if hdrs_end > a.len() || n_chunks == 0 {
                return HistSlice::Empty;
            }
            let hdrs = &a[hdrs_start..hdrs_end];
            let pay_len = read_chunk_hdr(hdrs, n_chunks - 1).end_off as usize;
            if hdrs_end + pay_len > a.len() {
                return HistSlice::Empty;
            }
            HistSlice::Chunked {
                total_count: w0 & CNT_MASK,
                last_tx,
                n_chunks,
                hdrs,
                payloads: &a[hdrs_end..hdrs_end + pay_len],
            }
        }
    }
}

// --- HistorySegment ---

/// Monotonic cached `local_tx -> (block_num, tx_index)` mapper avoiding repeated binary searches.
pub struct TxBlockMapper<'a> {
    seg: &'a HistorySegment,
    n: usize,
    desc: bool,
    cur: usize,
    lo_tx: u32,
    hi_tx: u32,
}

impl<'a> TxBlockMapper<'a> {
    #[inline(always)]
    pub fn map(&mut self, local_tx: u32) -> Option<(u64, u32)> {
        if self.cur < self.n {
            if local_tx >= self.lo_tx && local_tx < self.hi_tx {
                return Some((self.seg.lo_block + self.cur as u64, local_tx - self.lo_tx));
            }
            if !self.desc {
                let nxt = self.cur + 1;
                if nxt < self.n {
                    let e = self.seg.tx_cum(nxt + 1);
                    if local_tx >= self.hi_tx && local_tx < e {
                        self.cur = nxt;
                        self.lo_tx = self.hi_tx;
                        self.hi_tx = e;
                        return Some((self.seg.lo_block + nxt as u64, local_tx - self.lo_tx));
                    }
                }
            } else if self.cur > 0 {
                let prv = self.cur - 1;
                let s = self.seg.tx_cum(prv);
                if local_tx < self.lo_tx && local_tx >= s {
                    self.cur = prv;
                    self.hi_tx = self.lo_tx;
                    self.lo_tx = s;
                    return Some((self.seg.lo_block + prv as u64, local_tx - s));
                }
            }
        }
        let (mut lo, mut hi) = if self.cur < self.n {
            if !self.desc && local_tx >= self.hi_tx {
                (self.cur + 1, self.n)
            } else if self.desc && local_tx < self.lo_tx {
                (0, self.cur)
            } else {
                (0, self.n)
            }
        } else {
            (0, self.n)
        };
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            if self.seg.tx_cum(mid + 1) <= local_tx {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= self.n {
            return None;
        }
        let s = self.seg.tx_cum(lo);
        self.cur = lo;
        self.lo_tx = s;
        self.hi_tx = self.seg.tx_cum(lo + 1);
        Some((self.seg.lo_block + lo as u64, local_tx - s))
    }
}

pub struct HistorySegment {
    pub id: u64,
    pub dir_path: PathBuf,
    pub arena_path: PathBuf,
    pub fuse_path: PathBuf,
    pub blk_path: Option<PathBuf>,
    pub lo_block: u64,
    pub hi_block: u64,
    pub flags: u32,
    pub hi_hash: [u8; 32],
    pub total_txs: u32,
    pub all_traced_flag: bool,
    dir_mmap: Mmap,
    arena_mmap: Mmap,
    blk_mmap: Option<Mmap>,
    fuse: ShardedFuse8,
    tx_cum: Vec<u32>,
    buckets: Vec<u32>,
    traced_bits_off: usize,
    slots_off: usize,
}

impl HistorySegment {
    pub fn seg_name(id: u64) -> String {
        format!("seg.{id:06}")
    }

    pub fn open(dir: &Path, id: u64, require_blk: bool) -> io::Result<Arc<Self>> {
        Self::open_inner(dir, id, require_blk, true)
    }

    /// Opens segment metadata/header without full-file CRC scanning (still validates magic,
    /// footer, flags, and bounds). Use ONLY for pre-open inspection before a single verified
    /// `TieredStore::open*` pass so startup never reads the entire index twice.
    pub fn open_unverified(dir: &Path, id: u64) -> io::Result<Arc<Self>> {
        Self::open_inner(dir, id, false, false)
    }

    fn open_inner(
        dir: &Path,
        id: u64,
        require_blk: bool,
        verify_crc: bool,
    ) -> io::Result<Arc<Self>> {
        let name = Self::seg_name(id);
        let (dir_path, arena_path, fuse_path, blk_candidate) = (
            dir.join(format!("{name}.dir")),
            dir.join(format!("{name}.arena")),
            dir.join(format!("{name}.fuse")),
            dir.join(format!("{name}.blk")),
        );
        if verify_crc {
            verify_file_crc(&dir_path, &format!("{name}.dir"))?;
            verify_file_crc(&arena_path, &format!("{name}.arena"))?;
        }
        let dir_mmap = Mmap::open(&dir_path)?;
        dir_mmap.advise(MADV_RANDOM);
        let d = dir_mmap.as_slice();
        if d.len() < HIST_HDR_LEN + 8 || &d[0..8] != HIST_MAGIC || &d[d.len() - 4..] != FOOTER_MAGIC
        {
            return Err(bad(format!("{name}.dir: bad HIST0003 magic or HEND footer")));
        }
        let (lo_block, hi_block) = (rd64(d, 8), rd64(d, 16));
        if hi_block < lo_block {
            return Err(bad(format!("{name}.dir: bad block range")));
        }
        let (total_txs, flags) = (rd32(d, 24), rd32(d, 28));
        if (flags & !HIST_KNOWN_FLAGS) != 0 {
            return Err(bad(format!("{name}.dir: unknown HIST0003 flags {flags:#x}")));
        }
        let total_keys = rd64(d, 32);
        let (tx_cum_off, buckets_off, slots_off) =
            (rd64(d, 40) as usize, rd64(d, 48) as usize, rd64(d, 56) as usize);
        let hi_hash: [u8; 32] = d[64..96].try_into().unwrap();
        let (traced_bits_off, traced_bits_len) = (rd64(d, 96) as usize, rd64(d, 104) as usize);

        let body_end = d.len() - 8;
        let n_blks_u64 = hi_block
            .checked_sub(lo_block)
            .and_then(|x| x.checked_add(1))
            .ok_or_else(|| bad(format!("{name}.dir: block range overflow")))?;
        if total_keys > u32::MAX as u64 || n_blks_u64 > (body_end as u64 / 4) {
            return Err(bad(format!("{name}.dir: total_keys or block count out of bounds")));
        }
        let n_blks = n_blks_u64 as usize;
        if tx_cum_off < HIST_HDR_LEN
            || tx_cum_off.saturating_add((n_blks + 1).saturating_mul(4)) > body_end
            || traced_bits_len < n_blks.div_ceil(8)
            || traced_bits_off.saturating_add(traced_bits_len) > body_end
            || buckets_off.saturating_add((NUM_BUCKETS + 1) * 8) > body_end
            || slots_off.saturating_add((total_keys as usize).saturating_mul(8)) > body_end
        {
            return Err(bad(format!("{name}.dir: truncated or corrupt section bounds")));
        }

        let arena_mmap = Mmap::open(&arena_path)?;
        arena_mmap.advise(MADV_RANDOM);
        let ad = arena_mmap.as_slice();
        if ad.len() < 8 || &ad[ad.len() - 4..] != FOOTER_MAGIC {
            return Err(bad(format!("{name}.arena: missing HEND footer")));
        }

        let fuse_raw = fs::read(&fuse_path)?;
        verify_footer_crc(&fuse_raw, &format!("{name}.fuse"))?;
        let fuse = ShardedFuse8::parse(&fuse_raw[..fuse_raw.len() - 8])?;

        let blk_mmap = if blk_candidate.try_exists()? {
            if verify_crc {
                verify_file_crc(&blk_candidate, &format!("{name}.blk"))?;
            }
            let bm = Mmap::open(&blk_candidate)?;
            bm.advise(MADV_RANDOM);
            let bd = bm.as_slice();
            if bd.len() < BLK_HDR_LEN + n_blks * BREF_REC_LEN + 8
                || &bd[0..8] != BLK_MAGIC
                || &bd[bd.len() - 4..] != FOOTER_MAGIC
            {
                return Err(bad(format!("{name}.blk: bad MIPB0001 header or truncated")));
            }
            if rd64(bd, 8) != lo_block || rd64(bd, 16) != hi_block {
                return Err(bad(format!("{name}.blk: bounds mismatch")));
            }
            Some(bm)
        } else if require_blk || (flags & HIST_FLAG_HAS_BLK) != 0 {
            return Err(io::Error::new(io::ErrorKind::NotFound, format!("{name}.blk missing")));
        } else {
            None
        };

        let all_traced_flag =
            (0..n_blks).all(|i| (d[traced_bits_off + (i >> 3)] & (1 << (i & 7))) != 0);
        let mut tx_cum = Vec::with_capacity(n_blks + 1);
        let mut prev_tx = 0u32;
        for i in 0..=n_blks {
            let v = rd32(d, tx_cum_off + i * 4);
            if (i == 0 && v != 0) || (i > 0 && v < prev_tx) {
                return Err(bad(format!("{name}.dir: corrupt non-monotonic tx_cum")));
            }
            prev_tx = v;
            tx_cum.push(v);
        }
        if prev_tx != total_txs {
            return Err(bad(format!("{name}.dir: tx_cum tail {prev_tx} != total_txs {total_txs}")));
        }
        let mut buckets = Vec::with_capacity(NUM_BUCKETS + 1);
        let mut prev_b = 0u64;
        for i in 0..=NUM_BUCKETS {
            let v = rd64(d, buckets_off + i * 8);
            if (i == 0 && v != 0) || v > total_keys || (i > 0 && v < prev_b) {
                return Err(bad(format!("{name}.dir: corrupt bucket offsets")));
            }
            prev_b = v;
            buckets.push(v as u32);
        }
        if prev_b != total_keys {
            return Err(bad(format!("{name}.dir: buckets tail {prev_b} != total_keys {total_keys}")));
        }

        Ok(Arc::new(Self {
            id,
            dir_path,
            arena_path,
            fuse_path,
            blk_path: blk_mmap.is_some().then_some(blk_candidate),
            lo_block,
            hi_block,
            flags,
            hi_hash,
            total_txs,
            all_traced_flag,
            dir_mmap,
            arena_mmap,
            blk_mmap,
            fuse,
            tx_cum,
            buckets,
            traced_bits_off,
            slots_off,
        }))
    }

    pub fn verify_integrity(&self) -> io::Result<()> {
        verify_file_crc(&self.dir_path, &self.dir_path.display().to_string())?;
        verify_file_crc(&self.arena_path, &self.arena_path.display().to_string())?;
        let fuse_raw = fs::read(&self.fuse_path)?;
        verify_footer_crc(&fuse_raw, &self.fuse_path.display().to_string())?;
        if let Some(bp) = &self.blk_path {
            verify_file_crc(bp, &bp.display().to_string())?;
        }
        Ok(())
    }

    #[inline]
    pub fn byte_sizes(&self) -> (u64, u64, u64, u64) {
        let dir_b = self.dir_mmap.as_slice().len() as u64;
        let arena_b = self.arena_mmap.as_slice().len() as u64;
        let fuse_b = fs::metadata(&self.fuse_path).map(|m| m.len()).unwrap_or(0);
        let blk_b = self.blk_mmap.as_ref().map(|m| m.as_slice().len() as u64).unwrap_or(0);
        (dir_b, arena_b, fuse_b, blk_b)
    }

    #[inline]
    pub fn total_bytes(&self) -> u64 {
        let (d, a, f, b) = self.byte_sizes();
        d + a + f + b
    }

    #[inline]
    pub fn num_blocks(&self) -> usize {
        (self.hi_block - self.lo_block) as usize + 1
    }

    #[inline(always)]
    pub fn tx_cum(&self, idx: usize) -> u32 {
        self.tx_cum[idx]
    }

    #[inline]
    pub fn is_block_traced(&self, blk: u64) -> bool {
        if blk < self.lo_block || blk > self.hi_block {
            return false;
        }
        if self.all_traced_flag {
            return true;
        }
        let i = (blk - self.lo_block) as usize;
        (self.dir_mmap.as_slice()[self.traced_bits_off + (i >> 3)] & (1 << (i & 7))) != 0
    }

    #[inline]
    pub fn all_traced_in(&self, lo: u64, hi: u64) -> bool {
        let a = lo.max(self.lo_block);
        let b = hi.min(self.hi_block);
        if a > b || self.all_traced_flag {
            return true;
        }
        let bits = &self.dir_mmap.as_slice()[self.traced_bits_off..];
        let mut i = (a - self.lo_block) as usize;
        let end = (b - self.lo_block) as usize + 1;
        // Leading unaligned bits
        while i < end && (i & 7) != 0 {
            if (bits[i >> 3] & (1 << (i & 7))) == 0 {
                return false;
            }
            i += 1;
        }
        if i >= end {
            return true;
        }
        // Fast 64-bit word scan (64 blocks per instruction)
        let mut byte_i = i >> 3;
        let full_bytes = end >> 3;
        while byte_i + 8 <= full_bytes {
            let w = u64::from_le_bytes(bits[byte_i..byte_i + 8].try_into().unwrap());
            if w != u64::MAX {
                return false;
            }
            byte_i += 8;
        }
        while byte_i < full_bytes {
            if bits[byte_i] != 0xff {
                return false;
            }
            byte_i += 1;
        }
        // Trailing partial byte
        i = byte_i << 3;
        while i < end {
            if (bits[i >> 3] & (1 << (i & 7))) == 0 {
                return false;
            }
            i += 1;
        }
        true
    }

    #[inline]
    pub fn block_ref(&self, blk: u64) -> Option<BlockRef> {
        if blk < self.lo_block || blk > self.hi_block {
            return None;
        }
        let d = self.blk_mmap.as_ref()?.as_slice();
        let off = BLK_HDR_LEN + (blk - self.lo_block) as usize * BREF_REC_LEN;
        Some(BlockRef {
            number: blk,
            hash: d[off..off + 32].try_into().unwrap(),
            parent_hash: d[off + 32..off + 64].try_into().unwrap(),
            miner: d[off + 64..off + 84].try_into().unwrap(),
            timestamp: rd64(d, off + 84),
        })
    }

    #[inline]
    pub fn tx_count(&self, blk: u64) -> Option<u32> {
        if blk < self.lo_block || blk > self.hi_block {
            return None;
        }
        let i = (blk - self.lo_block) as usize;
        Some(self.tx_cum(i + 1).saturating_sub(self.tx_cum(i)))
    }

    #[inline]
    pub fn range_tx_bounds(&self, lo_blk: u64, hi_blk: u64) -> Option<(u32, u32)> {
        let a = lo_blk.max(self.lo_block);
        let b = hi_blk.min(self.hi_block);
        if a > b {
            return None;
        }
        let lo = self.tx_cum((a - self.lo_block) as usize);
        let hi_excl = self.tx_cum((b - self.lo_block) as usize + 1);
        if hi_excl <= lo {
            None
        } else {
            Some((lo, hi_excl - 1))
        }
    }

    #[inline]
    pub fn local_tx_to_block(&self, local_tx: u32) -> Option<(u64, u32)> {
        let n = self.num_blocks();
        let mut lo = 0usize;
        let mut hi = n;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            if self.tx_cum(mid + 1) <= local_tx {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        if lo >= n {
            return None;
        }
        let start = self.tx_cum(lo);
        Some((self.lo_block + lo as u64, local_tx - start))
    }

    #[inline]
    pub fn tx_block_mapper(&self, desc: bool) -> TxBlockMapper<'_> {
        TxBlockMapper {
            seg: self,
            n: self.num_blocks(),
            desc,
            cur: usize::MAX,
            lo_tx: 0,
            hi_tx: 0,
        }
    }

    #[inline(always)]
    fn bucket_bounds(&self, b: usize) -> (usize, usize) {
        (self.buckets[b] as usize, self.buckets[b + 1] as usize)
    }

    #[inline]
    fn read_slot(&self, idx: usize) -> u64 {
        rd64(self.dir_mmap.as_slice(), self.slots_off + idx * 8)
    }

    #[inline]
    pub fn lookup_hash(&self, h42: u64) -> HistSlice<'_> {
        let h = h42 & H42_MASK;
        if !self.fuse.may_contain_hash(h) {
            return HistSlice::Empty;
        }
        let b = bucket_of(h);
        let want_suf = h >> 18;
        let (mut l, mut r) = self.bucket_bounds(b);
        while l < r {
            let m = l + ((r - l) >> 1);
            let sl = self.read_slot(m);
            let suf = sl >> 40;
            if suf < want_suf {
                l = m + 1;
            } else if suf > want_suf {
                r = m;
            } else {
                return self.decode_val40(sl & VAL40_MASK);
            }
        }
        HistSlice::Empty
    }

    #[inline]
    fn decode_val40(&self, val40: u64) -> HistSlice<'_> {
        decode_val40_from(self.arena_mmap.as_slice(), val40)
    }

    pub fn cursor_hashes<'a>(
        &'a self,
        clauses: &[Vec<u64>],
        lo_blk: u64,
        hi_blk: u64,
        desc: bool,
    ) -> HistClauseCursor<'a> {
        let Some((lo_tx, hi_tx)) = self.range_tx_bounds(lo_blk, hi_blk) else {
            return HistClauseCursor::empty(desc);
        };
        let mut slices = Vec::with_capacity(clauses.len());
        for cl in clauses {
            let mut scl = Vec::with_capacity(cl.len());
            for &h in cl {
                let s = self.lookup_hash(h);
                if !s.is_empty() {
                    scl.push(s);
                }
            }
            if scl.is_empty() {
                return HistClauseCursor::empty(desc);
            }
            slices.push(scl);
        }
        HistClauseCursor::new(slices, lo_tx, hi_tx, desc)
    }

    pub fn remove_files(dir: &Path, id: u64) {
        let name = Self::seg_name(id);
        for ext in ["dir", "arena", "fuse", "blk", "dir.tmp", "arena.tmp", "fuse.tmp", "blk.tmp"] {
            let _ = fs::remove_file(dir.join(format!("{name}.{ext}")));
        }
    }
}

/// Shared streaming file writer + scratch buffers for building or merging a `HIST0003` segment.
struct SegWriters<'a> {
    dir: &'a Path,
    id: u64,
    guard: SegCleanupGuard<'a>,
    aw: CrcWriter,
    dw: DirWriter,
    sfw: StreamingFuseWriter,
    bw: Option<CrcWriter>,
    buckets: Vec<u64>,
    arena_off: u64,
    tmp_vals: Vec<u32>,
    tmp_hdrs: Vec<u8>,
    tmp_pay: Vec<u8>,
}

impl<'a> SegWriters<'a> {
    fn create(
        dir: &'a Path,
        id: u64,
        lo: u64,
        hi: u64,
        tx_cum_len: usize,
        traced_bits_len: usize,
        write_blk: bool,
    ) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let guard = SegCleanupGuard { dir, id, armed: true };
        let name = HistorySegment::seg_name(id);
        let aw = CrcWriter::create(&dir.join(format!("{name}.arena.tmp")), 1 << 20)?;
        let dw = DirWriter::create(&dir.join(format!("{name}.dir.tmp")), tx_cum_len, traced_bits_len)?;
        let sfw = StreamingFuseWriter::create(&dir.join(format!("{name}.fuse.tmp")))?;
        let bw = if write_blk {
            let mut w = CrcWriter::create(&dir.join(format!("{name}.blk.tmp")), 256 * 1024)?;
            w.write_all(BLK_MAGIC)?;
            w.write_all(&lo.to_le_bytes())?;
            w.write_all(&hi.to_le_bytes())?;
            w.write_all(&id.to_le_bytes())?;
            Some(w)
        } else {
            None
        };
        Ok(Self {
            dir,
            id,
            guard,
            aw,
            dw,
            sfw,
            bw,
            buckets: vec![0u64; NUM_BUCKETS + 1],
            arena_off: 0,
            tmp_vals: Vec::new(),
            tmp_hdrs: Vec::new(),
            tmp_pay: Vec::new(),
        })
    }

    fn push_arena_slot(&mut self, h42: u64, off: u64) -> io::Result<()> {
        self.dw.push_slot(((h42 >> 18) << 40) | ARENA_BIT | (off & OFF39_MASK))
    }

    fn check_arena_off(&self) -> io::Result<u64> {
        if self.arena_off > OFF39_MASK {
            return Err(bad(format!("HIST0003: arena offset {} exceeds 39-bit limit", self.arena_off)));
        }
        Ok(self.arena_off)
    }

    fn write_arena_flat(&mut self, h42: u64, cnt: u32, pay: &[u8]) -> io::Result<()> {
        let off = self.check_arena_off()?;
        let w0 = ((pay.len() as u32) << 16) | cnt;
        self.aw.write_all(&w0.to_le_bytes())?;
        self.aw.write_all(pay)?;
        self.arena_off += 4 + pay.len() as u64;
        self.push_arena_slot(h42, off)
    }

    fn write_arena_chunked(
        &mut self,
        h42: u64,
        total_count: u32,
        last_tx: u32,
        n_chunks: u32,
        hdrs: &[u8],
        pay_prefix: &[u8],
        pay_tail: &[u8],
    ) -> io::Result<()> {
        let off = self.check_arena_off()?;
        self.aw.write_all(&(total_count | CHUNKED_BIT).to_le_bytes())?;
        self.aw.write_all(&last_tx.to_le_bytes())?;
        self.aw.write_all(&n_chunks.to_le_bytes())?;
        self.aw.write_all(hdrs)?;
        if !pay_prefix.is_empty() {
            self.aw.write_all(pay_prefix)?;
        }
        if !pay_tail.is_empty() {
            self.aw.write_all(pay_tail)?;
        }
        self.arena_off += 12 + hdrs.len() as u64 + pay_prefix.len() as u64 + pay_tail.len() as u64;
        self.push_arena_slot(h42, off)
    }

    fn write_entry(&mut self, h42: u64, vals: &[u32]) -> io::Result<()> {
        if vals.is_empty() {
            return Ok(());
        }
        let hsuf = h42 >> 18;
        if vals.len() == 1 {
            return self.dw.push_slot((hsuf << 40) | (vals[0] as u64));
        }
        if vals.len() == 2 {
            let d = vals[1].wrapping_sub(vals[0]);
            if d > 0 && d <= 127 {
                return self.dw.push_slot((hsuf << 40) | ((d as u64) << 32) | (vals[0] as u64));
            }
        }
        if vals.len() <= SUBBLOCK_LEN {
            let mut pay = std::mem::take(&mut self.tmp_pay);
            pay.clear();
            put_varint(vals[0], &mut pay);
            for j in 1..vals.len() {
                put_varint(vals[j] - vals[j - 1], &mut pay);
            }
            let r = self.write_arena_flat(h42, vals.len() as u32, &pay);
            self.tmp_pay = pay;
            r
        } else {
            let mut hdrs = std::mem::take(&mut self.tmp_hdrs);
            let mut pay = std::mem::take(&mut self.tmp_pay);
            hdrs.clear();
            pay.clear();
            let mut n_chunks = 0u32;
            for chunk in vals.chunks(SUBBLOCK_LEN) {
                encode_chunk_into(chunk, 0, &mut hdrs, &mut pay);
                n_chunks += 1;
            }
            let r = self.write_arena_chunked(
                h42,
                vals.len() as u32,
                *vals.last().unwrap(),
                n_chunks,
                &hdrs,
                &[],
                &pay,
            );
            self.tmp_hdrs = hdrs;
            self.tmp_pay = pay;
            r
        }
    }

    /// Shifts a single slice by `+base_tx` with zero inner-delta decompression for `Flat` and `Chunked`.
    fn copy_slice_shifted(&mut self, h42: u64, sl: HistSlice<'_>, base_tx: u32) -> io::Result<()> {
        let shift = |v: u32| v.checked_add(base_tx).ok_or_else(|| bad("HIST0003: shifted txNum overflow"));
        let hsuf = h42 >> 18;
        match sl {
            HistSlice::Empty => Ok(()),
            HistSlice::Inline1(tx) => self.dw.push_slot((hsuf << 40) | (shift(tx)? as u64)),
            HistSlice::Inline2(a, b) => {
                let d = b.checked_sub(a).ok_or_else(|| bad("HIST0003: corrupt Inline2 order"))?;
                self.dw.push_slot((hsuf << 40) | ((d as u64) << 32) | (shift(a)? as u64))
            }
            HistSlice::Flat { cnt, bytes } => {
                if base_tx == 0 {
                    return self.write_arena_flat(h42, cnt, bytes);
                }
                let (first, after_first) = get_varint(bytes, 0);
                let mut pay = std::mem::take(&mut self.tmp_pay);
                pay.clear();
                put_varint(shift(first)?, &mut pay);
                pay.extend_from_slice(&bytes[after_first..]);
                let r = self.write_arena_flat(h42, cnt, &pay);
                self.tmp_pay = pay;
                r
            }
            HistSlice::Chunked { total_count, last_tx, n_chunks, hdrs, payloads } => {
                if base_tx == 0 {
                    return self.write_arena_chunked(
                        h42, total_count, last_tx, n_chunks as u32, hdrs, payloads, &[],
                    );
                }
                let mut th = std::mem::take(&mut self.tmp_hdrs);
                th.clear();
                for ci in 0..n_chunks {
                    let ch = read_chunk_hdr(hdrs, ci);
                    push_chunk_hdr(&mut th, ch.count, shift(ch.first_tx)?, shift(ch.last_tx)?, ch.end_off);
                }
                let r = self.write_arena_chunked(
                    h42, total_count, shift(last_tx)?, n_chunks as u32, &th, payloads, &[],
                );
                self.tmp_hdrs = th;
                r
            }
        }
    }

    fn append_slice_zero_copy(&mut self, h42: u64, old: HistSlice<'_>, add_vals: &[u32]) -> io::Result<()> {
        if add_vals.is_empty() {
            return self.copy_slice_shifted(h42, old, 0);
        }
        match old {
            HistSlice::Empty => self.write_entry(h42, add_vals),
            HistSlice::Inline1(tx) | HistSlice::Inline2(tx, _) => {
                let mut v = std::mem::take(&mut self.tmp_vals);
                v.clear();
                v.push(tx);
                if let HistSlice::Inline2(_, b) = old {
                    v.push(b);
                }
                v.extend_from_slice(add_vals);
                let r = self.write_entry(h42, &v);
                self.tmp_vals = v;
                r
            }
            HistSlice::Flat { cnt, bytes } => {
                let tot = cnt as usize + add_vals.len();
                if tot <= SUBBLOCK_LEN {
                    let (_, mut prev) = flat_first_last(cnt, bytes);
                    let mut pay = std::mem::take(&mut self.tmp_pay);
                    pay.clear();
                    pay.extend_from_slice(bytes);
                    for &t in add_vals {
                        let diff = t.checked_sub(prev)
                            .ok_or_else(|| bad("corrupt non-monotonic flat postings during merge"))?;
                        put_varint(diff, &mut pay);
                        prev = t;
                    }
                    let r = self.write_arena_flat(h42, tot as u32, &pay);
                    self.tmp_pay = pay;
                    r
                } else {
                    let mut v = std::mem::take(&mut self.tmp_vals);
                    v.clear();
                    v.reserve(tot);
                    decode_dv_each(cnt as usize, bytes, |_, x| v.push(x));
                    v.extend_from_slice(add_vals);
                    let r = self.write_entry(h42, &v);
                    self.tmp_vals = v;
                    r
                }
            }
            HistSlice::Chunked { total_count, n_chunks, hdrs, payloads, .. } => {
                if n_chunks == 0 {
                    return Err(bad("corrupt zero-chunk entry during merge"));
                }
                let last_idx = n_chunks - 1;
                let last_ch = read_chunk_hdr(hdrs, last_idx);
                let mut tv = std::mem::take(&mut self.tmp_vals);
                let (full_chunks, tail_slice): (usize, &[u32]) =
                    if (last_ch.count & CHUNK_CNT_MASK) as usize == SUBBLOCK_LEN {
                        (n_chunks, add_vals)
                    } else {
                        let mut arr = [0u32; SUBBLOCK_LEN];
                        let n_dec = decode_chunk_array(
                            last_ch, chunk_payload(hdrs, payloads, last_idx, last_ch), &mut arr,
                        );
                        tv.clear();
                        tv.extend_from_slice(&arr[..n_dec]);
                        tv.extend_from_slice(add_vals);
                        (last_idx, tv.as_slice())
                    };
                let prefix_pay_end = if full_chunks > 0 {
                    read_chunk_hdr(hdrs, full_chunks - 1).end_off
                } else {
                    0
                };
                let mut th = std::mem::take(&mut self.tmp_hdrs);
                let mut tp = std::mem::take(&mut self.tmp_pay);
                th.clear();
                th.extend_from_slice(&hdrs[..full_chunks * 16]);
                tp.clear();
                let mut n_new = 0usize;
                for chunk in tail_slice.chunks(SUBBLOCK_LEN) {
                    encode_chunk_into(chunk, prefix_pay_end, &mut th, &mut tp);
                    n_new += 1;
                }
                let tot = total_count
                    .checked_add(add_vals.len() as u32)
                    .filter(|&t| t <= CNT_MASK)
                    .ok_or_else(|| bad("HIST0003: count overflow"))?;
                let r = self.write_arena_chunked(
                    h42,
                    tot,
                    *add_vals.last().unwrap(),
                    (full_chunks + n_new) as u32,
                    &th,
                    &payloads[..prefix_pay_end as usize],
                    &tp,
                );
                self.tmp_vals = tv;
                self.tmp_hdrs = th;
                self.tmp_pay = tp;
                r
            }
        }
    }

    fn commit(
        mut self,
        lo_block: u64,
        hi_block: u64,
        flags: u32,
        hi_hash: &[u8; 32],
        tx_cum: &[u32],
        traced_bits: &[u8],
    ) -> io::Result<Arc<HistorySegment>> {
        self.buckets[NUM_BUCKETS] = self.dw.slot_count();
        check_failpoint("seg.write")?;
        let name = HistorySegment::seg_name(self.id);
        self.aw.finish()?;
        let _ = self.dw.finish(lo_block, hi_block, flags, hi_hash, tx_cum, traced_bits, &self.buckets)?;
        self.sfw.finish()?;
        let has_blk = self.bw.is_some();
        if let Some(bw) = self.bw.take() {
            bw.finish()?;
        }
        if self.arena_off >= (512 << 20) {
            let _ = drop_file_cache(&self.dir.join(format!("{name}.arena.tmp")));
            let _ = drop_file_cache(&self.dir.join(format!("{name}.dir.tmp")));
        }
        for ext in [".arena", ".fuse", ".dir"] {
            fs::rename(self.dir.join(format!("{name}{ext}.tmp")), self.dir.join(format!("{name}{ext}")))?;
        }
        if has_blk {
            fs::rename(self.dir.join(format!("{name}.blk.tmp")), self.dir.join(format!("{name}.blk")))?;
        }
        sync_dir(self.dir)?;
        let res = HistorySegment::open_inner(self.dir, self.id, has_blk, false)?;
        self.guard.armed = false;
        Ok(res)
    }
}

fn decode_slice_shifted_into(sl: HistSlice<'_>, base_tx: u32, out: &mut Vec<u32>) {
    match sl {
        HistSlice::Empty => {}
        HistSlice::Inline1(tx) => out.push(tx.wrapping_add(base_tx)),
        HistSlice::Inline2(a, b) => {
            out.push(a.wrapping_add(base_tx));
            out.push(b.wrapping_add(base_tx));
        }
        HistSlice::Flat { cnt, bytes } => {
            out.reserve(cnt as usize);
            decode_dv_each(cnt as usize, bytes, |_, v| out.push(v.wrapping_add(base_tx)));
        }
        HistSlice::Chunked { total_count, n_chunks, hdrs, payloads, .. } => {
            out.reserve((total_count as usize).min(1 << 24));
            let mut tmp = [0u32; SUBBLOCK_LEN];
            for ci in 0..n_chunks {
                let ch = read_chunk_hdr(hdrs, ci);
                let cnt = decode_chunk_array(ch, chunk_payload(hdrs, payloads, ci, ch), &mut tmp);
                out.extend(tmp[..cnt].iter().map(|&v| v.wrapping_add(base_tx)));
            }
        }
    }
}

/// Streaming outer-shard (`0..256`) builder for one immutable `HIST0003` segment.
pub struct HistStreamBuilder<'a> {
    lo: u64,
    hi: u64,
    seg_flags: u32,
    hi_hash: [u8; 32],
    tx_cum: &'a [u32],
    traced_bits: &'a [u8],
    w: SegWriters<'a>,
    inner_buckets: Vec<Vec<(u64, u32)>>,
}

impl<'a> HistStreamBuilder<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        dir: &'a Path,
        id: u64,
        lo: u64,
        hi: u64,
        flags: u32,
        hi_hash: &[u8; 32],
        tx_cum: &'a [u32],
        traced_bits: &'a [u8],
        brefs: Option<&[BlockRef]>,
    ) -> io::Result<Self> {
        let n = hi
            .checked_sub(lo)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| bad_in("bad segment range"))? as usize;
        if tx_cum.len() != n + 1 || traced_bits.len() != n.div_ceil(8) {
            return Err(bad_in("tx_cum or traced_bits length mismatch"));
        }
        let seg_flags = if brefs.is_some() {
            flags | HIST_FLAG_HAS_BLK
        } else {
            flags & !HIST_FLAG_HAS_BLK
        };
        let mut w = SegWriters::create(dir, id, lo, hi, tx_cum.len(), traced_bits.len(), brefs.is_some())?;
        if let Some(refs) = brefs {
            if refs.len() != n {
                return Err(bad_in("brefs length mismatch"));
            }
            let bw = w.bw.as_mut().unwrap();
            for bref in refs {
                bw.write_all(&bref.hash)?;
                bw.write_all(&bref.parent_hash)?;
                bw.write_all(&bref.miner)?;
                bw.write_all(&bref.timestamp.to_le_bytes())?;
            }
        }
        Ok(Self {
            lo,
            hi,
            seg_flags,
            hi_hash: *hi_hash,
            tx_cum,
            traced_bits,
            w,
            inner_buckets: vec![Vec::new(); INNER_BUCKETS],
        })
    }

    pub fn push_shard(&mut self, outer: usize, pairs: &mut Vec<(u64, u32)>) -> io::Result<()> {
        pairs.sort_unstable();
        pairs.dedup();
        let mut shard_keys = Vec::with_capacity(pairs.len());
        let mut prev_h = u64::MAX;
        for &(h42, tx) in pairs.iter() {
            if h42 != prev_h {
                shard_keys.push(h42);
                prev_h = h42;
            }
            self.inner_buckets[((h42 >> 8) & 0x3ff) as usize].push((h42, tx));
        }
        pairs.clear();
        self.w.sfw.push_shard(outer, shard_keys)?;
        let mut vals = Vec::new();
        for inner in 0..INNER_BUCKETS {
            self.w.buckets[(outer << 10) | inner] = self.w.dw.slot_count();
            let entries = &self.inner_buckets[inner];
            let mut i = 0usize;
            while i < entries.len() {
                let h42 = entries[i].0;
                vals.clear();
                while i < entries.len() && entries[i].0 == h42 {
                    vals.push(entries[i].1);
                    i += 1;
                }
                self.w.write_entry(h42, &vals)?;
            }
            self.inner_buckets[inner].clear();
        }
        Ok(())
    }

    pub fn finish(self) -> io::Result<Arc<HistorySegment>> {
        self.w.commit(self.lo, self.hi, self.seg_flags, &self.hi_hash, self.tx_cum, self.traced_bits)
    }
}

impl HistorySegment {
    /// Generic streaming builder shared by live block sealing (`build_from_blocks`) and
    /// offline Erigon CDN importing (`finalize_hist`).
    #[allow(clippy::too_many_arguments)]
    pub fn build_from_sharded_stream<F>(
        dir: &Path,
        id: u64,
        lo: u64,
        hi: u64,
        flags: u32,
        hi_hash: &[u8; 32],
        tx_cum: &[u32],
        traced_bits: &[u8],
        brefs: Option<&[BlockRef]>,
        mut load_shard: F,
    ) -> io::Result<Arc<Self>>
    where
        F: FnMut(usize, &mut Vec<(u64, u32)>) -> io::Result<()>,
    {
        let mut b = HistStreamBuilder::new(dir, id, lo, hi, flags, hi_hash, tx_cum, traced_bits, brefs)?;
        let mut pairs = Vec::new();
        for outer in 0..NUM_SHARDS {
            pairs.clear();
            load_shard(outer, &mut pairs)?;
            b.push_shard(outer, &mut pairs)?;
        }
        b.finish()
    }

    /// Build a new immutable `HIST0003` (+ `MIPB0001` `.blk`) segment directly from `TipBlock`s.
    pub fn build_from_blocks(
        dir: &Path,
        id: u64,
        blocks: &[Arc<TipBlock>],
        write_blk: bool,
    ) -> io::Result<Arc<Self>> {
        if blocks.is_empty() {
            return Err(bad_in("cannot build empty segment"));
        }
        let (lo, hi, n) = (blocks[0].bref.number, blocks.last().unwrap().bref.number, blocks.len());
        if hi - lo + 1 != n as u64 {
            return Err(bad_in("non-contiguous blocks in segment build"));
        }
        let hi_hash = blocks.last().unwrap().bref.hash;
        let mut tx_cum = Vec::with_capacity(n + 1);
        tx_cum.push(0u32);
        let mut traced_bits = vec![0u8; n.div_ceil(8)];
        let mut total_txs_u64 = 0u64;
        let mut shard_pairs: Vec<Vec<(u64, u32)>> = (0..NUM_SHARDS).map(|_| Vec::new()).collect();
        for (i, blk) in blocks.iter().enumerate() {
            let base = total_txs_u64 as u32;
            total_txs_u64 += blk.tx_count as u64;
            if total_txs_u64 > u32::MAX as u64 {
                return Err(bad_in("segment total_txs exceeds u32::MAX"));
            }
            tx_cum.push(total_txs_u64 as u32);
            if blk.has_traces {
                traced_bits[i >> 3] |= 1 << (i & 7);
            }
            for &p in &blk.postings {
                let h42 = p & H42_MASK;
                shard_pairs[(h42 & 0xff) as usize].push((h42, base + (p >> 42) as u32));
            }
        }
        let brefs: Option<Vec<BlockRef>> = write_blk.then(|| blocks.iter().map(|b| b.bref).collect());
        Self::build_from_sharded_stream(
            dir, id, lo, hi, 0, &hi_hash, &tx_cum, &traced_bits, brefs.as_deref(),
            |outer, out| {
                *out = std::mem::take(&mut shard_pairs[outer]);
                Ok(())
            },
        )
    }

    /// Zero-decompression N-way merge of contiguous `segs[0..k]` into a new segment `id`.
    pub fn merge_many(dir: &Path, id: u64, segs: &[Arc<HistorySegment>]) -> io::Result<Arc<Self>> {
        if segs.is_empty() {
            return Err(bad_in("cannot merge empty segment list"));
        }
        let (lo, hi, seg_flags) = (segs[0].lo_block, segs.last().unwrap().hi_block, segs[0].flags);
        if segs.iter().any(|s| s.flags != seg_flags) {
            return Err(bad_in("merge_many: cannot merge segments with different capability flags"));
        }
        let hi_hash = segs.last().unwrap().hi_hash;
        let n_blks = (hi - lo + 1) as usize;
        let write_blk = segs.iter().all(|s| s.blk_mmap.is_some());
        let out_flags = if write_blk { seg_flags | HIST_FLAG_HAS_BLK } else { seg_flags & !HIST_FLAG_HAS_BLK };

        let mut tx_cum = Vec::with_capacity(n_blks + 1);
        tx_cum.push(0u32);
        let mut traced_bits = vec![0u8; n_blks.div_ceil(8)];
        let mut seg_bases = Vec::with_capacity(segs.len());
        let (mut tx_base, mut blk_off, mut expect_lo) = (0u64, 0usize, lo);
        for seg in segs {
            if seg.lo_block != expect_lo {
                return Err(bad(format!("merge_many: non-contiguous segment {} != {expect_lo}", seg.lo_block)));
            }
            seg_bases.push(tx_base as u32);
            let sn = seg.num_blocks();
            for i in 0..sn {
                if seg.is_block_traced(seg.lo_block + i as u64) {
                    let gi = blk_off + i;
                    traced_bits[gi >> 3] |= 1 << (gi & 7);
                }
                let c = tx_base + seg.tx_cum(i + 1) as u64;
                if c > u32::MAX as u64 {
                    return Err(bad_in("merge_many: merged total_txs exceeds u32::MAX"));
                }
                tx_cum.push(c as u32);
            }
            tx_base += seg.total_txs as u64;
            blk_off += sn;
            expect_lo = seg.hi_block + 1;
        }

        let mut w = SegWriters::create(dir, id, lo, hi, tx_cum.len(), traced_bits.len(), write_blk)?;
        if let Some(bw) = w.bw.as_mut() {
            for seg in segs {
                let bm = seg.blk_mmap.as_ref().unwrap().as_slice();
                verify_footer_crc(bm, &format!("seg.{:06}.blk", seg.id))?;
                bw.write_all(&bm[BLK_HDR_LEN..BLK_HDR_LEN + seg.num_blocks() * BREF_REC_LEN])?;
            }
        }

        let k = segs.len();
        let (mut dir_maps, mut arena_maps) = (Vec::with_capacity(k), Vec::with_capacity(k));
        for seg in segs {
            let (dm, am) = (Mmap::open(&seg.dir_path)?, Mmap::open(&seg.arena_path)?);
            if dm.len() != seg.dir_mmap.len() || am.len() != seg.arena_mmap.len() {
                return Err(bad(format!("seg.{:06} size changed during merge", seg.id)));
            }
            dm.advise(MADV_SEQUENTIAL);
            am.advise(MADV_SEQUENTIAL);
            dir_maps.push(dm);
            arena_maps.push(am);
        }
        let read_in_slot = |j: usize, idx: usize| rd64(dir_maps[j].as_slice(), segs[j].slots_off + idx * 8);

        let mut curs = vec![(0usize, 0usize); k];
        let mut dir_crc: Vec<u32> = (0..k)
            .map(|j| crc32c_update(0, &dir_maps[j].as_slice()[..segs[j].slots_off]))
            .collect();
        let mut arena_crc = vec![0u32; k];
        let mut last_dir_drop: Vec<usize> = segs.iter().map(|s| s.slots_off).collect();
        let mut last_arena_drop = vec![0usize; k];
        let mut cur_arena_off = vec![0usize; k];
        let mut tmp_add: Vec<u32> = Vec::new();
        let mut hits: Vec<usize> = Vec::with_capacity(k);

        for outer in 0..NUM_SHARDS {
            let mut shard_keys: Vec<u64> = Vec::new();
            for inner in 0..INNER_BUCKETS {
                let b = (outer << 10) | inner;
                w.buckets[b] = w.dw.slot_count();
                for j in 0..k {
                    curs[j] = segs[j].bucket_bounds(b);
                }
                loop {
                    let mut min_suf = u64::MAX;
                    hits.clear();
                    for j in 0..k {
                        if curs[j].0 < curs[j].1 {
                            let suf = read_in_slot(j, curs[j].0) >> 40;
                            if suf < min_suf {
                                min_suf = suf;
                                hits.clear();
                                hits.push(j);
                            } else if suf == min_suf {
                                hits.push(j);
                            }
                        }
                    }
                    if hits.is_empty() {
                        break;
                    }
                    let h42 = h42_of(b, min_suf);
                    shard_keys.push(h42);

                    let take_slice = |j: usize, curs: &mut [(usize, usize)], cur_ao: &mut [usize]| -> HistSlice<'_> {
                        let val40 = read_in_slot(j, curs[j].0) & VAL40_MASK;
                        if (val40 & ARENA_BIT) != 0 {
                            cur_ao[j] = (val40 & OFF39_MASK) as usize;
                        }
                        curs[j].0 += 1;
                        decode_val40_from(arena_maps[j].as_slice(), val40)
                    };

                    if hits.len() == 1 {
                        let j = hits[0];
                        let sl = take_slice(j, &mut curs, &mut cur_arena_off);
                        w.copy_slice_shifted(h42, sl, seg_bases[j])?;
                    } else {
                        let zc_head = (hits[0] == 0).then(|| take_slice(0, &mut curs, &mut cur_arena_off));
                        tmp_add.clear();
                        for &j in &hits[usize::from(zc_head.is_some())..] {
                            let sl = take_slice(j, &mut curs, &mut cur_arena_off);
                            decode_slice_shifted_into(sl, seg_bases[j], &mut tmp_add);
                        }
                        if let Some(sl0) = zc_head {
                            w.append_slice_zero_copy(h42, sl0, &tmp_add)?;
                        } else {
                            w.write_entry(h42, &tmp_add)?;
                        }
                    }
                }
            }
            w.sfw.push_shard(outer, shard_keys)?;
            if (outer & 3) == 3 {
                let next_b = ((outer + 1) << 10).min(NUM_BUCKETS);
                for j in 0..k {
                    let dm = dir_maps[j].as_slice();
                    let d_end = (segs[j].slots_off + segs[j].buckets[next_b] as usize * 8)
                        .min(dm.len().saturating_sub(8));
                    if d_end > last_dir_drop[j] + (1 << 20) {
                        dir_crc[j] = crc32c_update(dir_crc[j], &dm[last_dir_drop[j]..d_end]);
                        advise_dontneed_slice(&dm[last_dir_drop[j]..d_end]);
                        last_dir_drop[j] = d_end;
                    }
                    let am = arena_maps[j].as_slice();
                    let a_end = cur_arena_off[j].min(am.len().saturating_sub(8));
                    if a_end > last_arena_drop[j] + (4 << 20) {
                        arena_crc[j] = crc32c_update(arena_crc[j], &am[last_arena_drop[j]..a_end]);
                        advise_dontneed_slice(&am[last_arena_drop[j]..a_end]);
                        last_arena_drop[j] = a_end;
                    }
                }
            }
        }
        for j in 0..k {
            verify_tail_crc(dir_maps[j].as_slice(), dir_crc[j], last_dir_drop[j], &format!("seg.{:06}.dir", segs[j].id))?;
            verify_tail_crc(arena_maps[j].as_slice(), arena_crc[j], last_arena_drop[j], &format!("seg.{:06}.arena", segs[j].id))?;
        }
        drop(dir_maps);
        drop(arena_maps);
        w.commit(lo, hi, out_flags, &hi_hash, &tx_cum, &traced_bits)
    }
}

struct SegCleanupGuard<'a> {
    dir: &'a Path,
    id: u64,
    armed: bool,
}

impl Drop for SegCleanupGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            HistorySegment::remove_files(self.dir, self.id);
        }
    }
}

// --- Append-only LVWL0003 Live Log + Pure-RAM Inverted Index ---

pub fn live_log_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("live.{id:06}.log"))
}

fn encode_live_record(blk: &TipBlock, out: &mut Vec<u8>) -> io::Result<()> {
    if blk.tx_count > MAX_BLOCK_TXS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("block {} tx_count {} exceeds 22-bit limit", blk.bref.number, blk.tx_count),
        ));
    }
    let rec_start = out.len();
    out.reserve(WAL_BLOCK_HDR_LEN + blk.postings.len() * 8 + 4);
    out.push(WAL_TAG_BLOCK);
    out.push(if blk.has_traces { WAL_FLAG_TRACED } else { 0 });
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&blk.bref.number.to_le_bytes());
    out.extend_from_slice(&blk.tx_count.to_le_bytes());
    out.extend_from_slice(&(blk.postings.len() as u32).to_le_bytes());
    out.extend_from_slice(&blk.bref.hash);
    out.extend_from_slice(&blk.bref.parent_hash);
    out.extend_from_slice(&blk.bref.miner);
    out.extend_from_slice(&blk.bref.timestamp.to_le_bytes());
    for &p in &blk.postings {
        out.extend_from_slice(&p.to_le_bytes());
    }
    let crc = crc32c(&out[rec_start..]);
    out.extend_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// Pure-RAM live tip index backed by an append-only `live.<id>.log` file.
pub struct LiveRam {
    pub blocks: VecDeque<Arc<TipBlock>>,
    pub end_offs: VecDeque<u64>, // file offset right after each block record in active live.<id>.log
    // h42 -> sorted unique list of ((block_num << 22) | tx_idx)
    pub inv: HashMap<u64, Vec<u64>>,
    /// Sorted untraced block numbers in `self.blocks`: O(1) when all traced, O(log U) range check!
    untraced: VecDeque<u64>,
}

impl LiveRam {
    pub fn new() -> Self {
        Self {
            blocks: VecDeque::new(),
            end_offs: VecDeque::new(),
            inv: HashMap::new(),
            untraced: VecDeque::new(),
        }
    }

    pub fn clone_ram(&self) -> Self {
        Self {
            blocks: self.blocks.clone(),
            end_offs: self.end_offs.clone(),
            inv: self.inv.clone(),
            untraced: self.untraced.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.blocks.len()
    }

    pub fn lo_block(&self) -> Option<u64> {
        self.blocks.front().map(|b| b.bref.number)
    }

    pub fn hi_block(&self) -> Option<u64> {
        self.blocks.back().map(|b| b.bref.number)
    }

    pub fn get_block(&self, num: u64) -> Option<&Arc<TipBlock>> {
        let lo = self.lo_block()?;
        if num < lo {
            return None;
        }
        self.blocks.get((num - lo) as usize)
    }

    pub fn push_ram(&mut self, blk: Arc<TipBlock>, end_off: u64) {
        let bnum = blk.bref.number;
        for &p in &blk.postings {
            let tx_idx = p >> 42;
            let h42 = p & H42_MASK;
            let entry = (bnum << TX_IDX_BITS) | (tx_idx & TX_IDX_MASK);
            let v = self.inv.entry(h42).or_default();
            if v.last().copied() != Some(entry) {
                v.push(entry);
            }
        }
        if !blk.has_traces {
            self.untraced.push_back(bnum);
        }
        self.blocks.push_back(blk);
        self.end_offs.push_back(end_off);
    }

    #[inline]
    pub fn all_traced_in(&self, lo: u64, hi: u64) -> bool {
        if self.untraced.is_empty() || lo > hi {
            return true;
        }
        let idx = self.untraced.partition_point(|&b| b < lo);
        self.untraced.get(idx).is_none_or(|&b| b > hi)
    }

    pub fn rollback_ram(&mut self, keep_block: u64) -> usize {
        let mut popped = 0usize;
        while let Some(back) = self.blocks.back() {
            if back.bref.number <= keep_block {
                break;
            }
            let blk = self.blocks.pop_back().unwrap();
            if !blk.has_traces && self.untraced.back() == Some(&blk.bref.number) {
                self.untraced.pop_back();
            }
            self.end_offs.pop_back();
            let bnum = blk.bref.number;
            for &p in &blk.postings {
                let h42 = p & H42_MASK;
                if let Some(v) = self.inv.get_mut(&h42) {
                    while v.last().map(|x| (*x >> TX_IDX_BITS) == bnum).unwrap_or(false) {
                        v.pop();
                    }
                    if v.is_empty() {
                        self.inv.remove(&h42);
                    }
                }
            }
            popped += 1;
        }
        popped
    }

    pub fn pop_front_n(&mut self, n: usize, new_end_offs: VecDeque<u64>) {
        let mut max_popped = 0u64;
        let mut touched: HashSet<u64> = HashSet::new();
        for _ in 0..n {
            let Some(blk) = self.blocks.pop_front() else {
                break;
            };
            if !blk.has_traces && self.untraced.front() == Some(&blk.bref.number) {
                self.untraced.pop_front();
            }
            max_popped = blk.bref.number;
            for &p in &blk.postings {
                touched.insert(p & H42_MASK);
            }
        }
        self.end_offs = new_end_offs;
        if touched.is_empty() {
            return;
        }
        let cutoff = (max_popped + 1) << TX_IDX_BITS;
        for h42 in touched {
            if let Some(v) = self.inv.get_mut(&h42) {
                let keep_from = v.partition_point(|&x| x < cutoff);
                if keep_from >= v.len() {
                    self.inv.remove(&h42);
                } else if keep_from > 0 {
                    v.drain(0..keep_from);
                    if v.len() * 4 < v.capacity() {
                        v.shrink_to_fit();
                    }
                }
            }
        }
        if self.inv.len() * 4 < self.inv.capacity() {
            self.inv.shrink_to_fit();
        }
    }

    pub fn clear(&mut self) {
        self.blocks.clear();
        self.end_offs.clear();
        self.inv.clear();
        self.untraced.clear();
    }

    /// Lazy zero-copy leapfrog CNF cursor over live RAM postings in `[lo_blk..=hi_blk]`.
    pub fn cursor_hashes<'a>(
        &'a self,
        clauses: &[Vec<u64>],
        lo_blk: u64,
        hi_blk: u64,
        desc: bool,
    ) -> LiveClauseCursor<'a> {
        LiveClauseCursor::new(&self.inv, clauses, lo_blk, hi_blk, desc)
    }

    /// Evaluate CNF clauses of 42-bit hashes on live RAM blocks in `[lo_blk..=hi_blk]`.
    #[cfg(test)]
    pub fn query_cnf(
        &self,
        clauses: &[Vec<u64>],
        lo_blk: u64,
        hi_blk: u64,
        desc: bool,
    ) -> Vec<(u64, u32)> {
        self.cursor_hashes(clauses, lo_blk, hi_blk, desc).collect()
    }

    /// Pulls ONE bounded wave of complete matching blocks (`<= max_blocks` blocks, `<= max_txs` txs)
    /// from `[lo_blk..=hi_blk]`, scanning at most `MAX_LIVE_SCAN_BLOCKS` per call so empty multi-filter
    /// intersections over 16k+ live blocks yield `live.state.read()` in ~10-15 µs instead of ~700 µs.
    /// Returns `(wave, next_block_bound)`.
    #[allow(clippy::too_many_arguments)]
    pub fn next_wave_blocks(
        &self,
        clauses: &[Vec<u64>],
        lo_blk: u64,
        hi_blk: u64,
        desc: bool,
        tx_desc: bool,
        max_blocks: usize,
        max_txs: usize,
    ) -> (Vec<(u64, Vec<u32>, BlockRef)>, Option<u64>) {
        if lo_blk > hi_blk || self.is_empty() || clauses.is_empty() {
            return (Vec::new(), None);
        }
        // O(1) short-circuit: if any CNF clause has zero postings overlapping [lo_blk..=hi_blk],
        // no block in the range can match (avoids looping empty scan windows on missing/rare keys).
        let lo_key = lo_blk << TX_IDX_BITS;
        let hi_key = (hi_blk << TX_IDX_BITS) | TX_IDX_MASK;
        for cl in clauses {
            let mut any = false;
            for &h in cl {
                if let Some(v) = self.inv.get(&h)
                    && !v.is_empty()
                    && *v.last().unwrap() >= lo_key
                    && v[0] <= hi_key
                {
                    any = true;
                    break;
                }
            }
            if !any {
                return (Vec::new(), None);
            }
        }
        let (win_lo, win_hi, has_more_after_win) = if desc {
            let wlo = lo_blk.max(hi_blk.saturating_sub(MAX_LIVE_SCAN_BLOCKS - 1));
            (wlo, hi_blk, wlo > lo_blk)
        } else {
            let whi = hi_blk.min(lo_blk.saturating_add(MAX_LIVE_SCAN_BLOCKS - 1));
            (lo_blk, whi, whi < hi_blk)
        };
        let mut wave: Vec<(u64, Vec<u32>, BlockRef)> = Vec::new();
        let mut wave_txs = 0usize;
        let mut cur_blk: Option<u64> = None;
        let mut cur_txs: Vec<u32> = Vec::new();
        let mut next_bound: Option<u64> = None;
        let mut push_blk = |prev: u64, txs: &mut Vec<u32>| -> bool {
            txs.sort_unstable();
            txs.dedup();
            if tx_desc && desc {
                txs.reverse();
            }
            if !wave.is_empty() && (wave.len() >= max_blocks || wave_txs + txs.len() > max_txs) {
                next_bound = Some(prev);
                return false;
            }
            if let Some(tb) = self.get_block(prev) {
                wave_txs += txs.len();
                wave.push((prev, std::mem::take(txs), tb.bref));
            } else {
                txs.clear();
            }
            true
        };
        for (b, ti) in self.cursor_hashes(clauses, win_lo, win_hi, desc) {
            if let Some(prev) = cur_blk {
                if prev == b {
                    cur_txs.push(ti);
                    continue;
                }
                if !push_blk(prev, &mut cur_txs) {
                    cur_blk = None;
                    break;
                }
            }
            cur_blk = Some(b);
            cur_txs.push(ti);
        }
        if let Some(prev) = cur_blk {
            push_blk(prev, &mut cur_txs);
        }
        if next_bound.is_none() && has_more_after_win {
            next_bound = Some(if desc { win_lo - 1 } else { win_hi + 1 });
        }
        (wave, next_bound)
    }
}

/// Zero-copy seekable slice cursor over a single live posting list `&[u64]`.
struct LiveSliceIter<'a> {
    slice: &'a [u64],
    pos: usize,
    end: usize,
    desc: bool,
}

impl<'a> LiveSliceIter<'a> {
    #[inline]
    fn new(v: &'a [u64], lo_key: u64, hi_key: u64, desc: bool) -> Option<Self> {
        if v.is_empty() || *v.last().unwrap() < lo_key || v[0] > hi_key {
            return None;
        }
        let pos = if v[0] >= lo_key {
            0
        } else {
            v.partition_point(|&x| x < lo_key)
        };
        let end = if *v.last().unwrap() <= hi_key {
            v.len()
        } else {
            v.partition_point(|&x| x <= hi_key)
        };
        if pos >= end {
            None
        } else {
            Some(Self {
                slice: v,
                pos,
                end,
                desc,
            })
        }
    }

    #[inline(always)]
    fn curr(&self) -> Option<u64> {
        if self.pos >= self.end {
            None
        } else if self.desc {
            Some(self.slice[self.end - 1])
        } else {
            Some(self.slice[self.pos])
        }
    }

    #[inline(always)]
    fn advance(&mut self) -> Option<u64> {
        if self.pos >= self.end {
            return None;
        }
        if self.desc {
            self.end -= 1;
        } else {
            self.pos += 1;
        }
        self.curr()
    }

    #[inline]
    fn seek(&mut self, target: u64) -> Option<u64> {
        let cur = self.curr()?;
        if !self.desc {
            if cur >= target {
                return Some(cur);
            }
            self.pos = gallop_first_false(self.pos + 1, self.end, |m| self.slice[m] < target);
        } else {
            if cur <= target {
                return Some(cur);
            }
            self.end = gallop_last_false(self.pos, self.end, |m| self.slice[m] > target)
                .map_or(self.pos, |i| i + 1);
        }
        self.curr()
    }
}

impl SeekCursor for LiveSliceIter<'_> {
    type Item = u64;
    #[inline(always)]
    fn curr(&self) -> Option<u64> {
        LiveSliceIter::curr(self)
    }
    #[inline(always)]
    fn advance(&mut self) -> Option<u64> {
        LiveSliceIter::advance(self)
    }
    #[inline]
    fn seek(&mut self, target: u64) -> Option<u64> {
        LiveSliceIter::seek(self, target)
    }
}

pub struct LiveClauseCursor<'a>(AndCursor<LiveSliceIter<'a>>);

impl<'a> LiveClauseCursor<'a> {
    pub fn empty() -> Self {
        Self(AndCursor::empty())
    }

    pub fn new(
        inv: &'a HashMap<u64, Vec<u64>>,
        raw_clauses: &[Vec<u64>],
        lo_blk: u64,
        hi_blk: u64,
        desc: bool,
    ) -> Self {
        if raw_clauses.is_empty() || lo_blk > hi_blk || inv.is_empty() {
            return Self::empty();
        }
        let lo_key = lo_blk << TX_IDX_BITS;
        let hi_key = (hi_blk << TX_IDX_BITS) | TX_IDX_MASK;
        let mut scored: Vec<(usize, OrCursor<LiveSliceIter<'a>>)> =
            Vec::with_capacity(raw_clauses.len());
        for cl in raw_clauses {
            let mut iters = Vec::with_capacity(cl.len());
            let mut est = 0usize;
            for &h in cl {
                if let Some(v) = inv.get(&(h & H42_MASK))
                    && let Some(it) = LiveSliceIter::new(v, lo_key, hi_key, desc)
                {
                    est += it.end - it.pos;
                    iters.push(it);
                }
            }
            let Some(or_it) = OrCursor::new(iters, desc) else {
                return Self::empty();
            };
            scored.push((est, or_it));
        }
        if scored.len() > 1 {
            scored.sort_by_key(|(est, _)| *est);
        }
        Self(AndCursor::from_clauses(
            scored.into_iter().map(|(_, it)| it).collect(),
            false,
        ))
    }
}

impl Iterator for LiveClauseCursor<'_> {
    type Item = (u64, u32);
    #[inline]
    fn next(&mut self) -> Option<(u64, u32)> {
        let v = self.0.next_item()?;
        Some((v >> TX_IDX_BITS, (v & TX_IDX_MASK) as u32))
    }
}

/// Replay `live.<id>.log` into a fresh `LiveRam`, verifying CRC32C and parent-hash chain.
/// Never truncates in place: returns `torn = true` if trailing bytes remain beyond the last valid record,
/// so the next write rotates cleanly via `heal_torn_live()` (zero-truncate design matching `TieredIndex.tla`).
fn open_and_replay_live_log(
    path: &Path,
    expect_first_block: u64,
    mut prev_hash: Option<[u8; 32]>,
    writable: bool,
) -> io::Result<(LiveRam, Option<File>, u64, bool)> {
    let raw = fs::read(path)?;
    if raw.len() < WAL_HEADER_LEN || &raw[0..8] != WAL_MAGIC {
        return Err(bad(format!("{}: bad LVWL0003 header", path.display())));
    }
    let file_first = rd64(&raw, 8);
    if file_first != expect_first_block {
        return Err(bad(format!(
            "{}: live log first_block {file_first} != expected {expect_first_block}",
            path.display()
        )));
    }
    let mut ram = LiveRam::new();
    let (mut pos, mut expect_blk) = (WAL_HEADER_LEN, expect_first_block);
    while pos + WAL_BLOCK_HDR_LEN + 4 <= raw.len() && raw[pos] == WAL_TAG_BLOCK {
        let flags = raw[pos + 1];
        let bnum = rd64(&raw, pos + 4);
        let tx_count = rd32(&raw, pos + 12);
        if tx_count > MAX_BLOCK_TXS {
            break;
        }
        let n_post = rd32(&raw, pos + 16) as usize;
        let Some(rec_len) = n_post.checked_mul(8).and_then(|n| n.checked_add(WAL_BLOCK_HDR_LEN + 4)) else {
            break;
        };
        if pos + rec_len > raw.len() || crc32c(&raw[pos..pos + rec_len - 4]) != rd32(&raw, pos + rec_len - 4) {
            break; // torn/corrupt tail record
        }
        let hash: [u8; 32] = raw[pos + 20..pos + 52].try_into().unwrap();
        let parent_hash: [u8; 32] = raw[pos + 52..pos + 84].try_into().unwrap();
        let miner: [u8; 20] = raw[pos + 84..pos + 104].try_into().unwrap();
        let timestamp = rd64(&raw, pos + 104);
        if bnum != expect_blk || prev_hash.is_some_and(|ph| parent_hash != ph) {
            return Err(bad(format!(
                "{}: chain mismatch at block {bnum} (expected {expect_blk})",
                path.display()
            )));
        }
        let p_off = pos + WAL_BLOCK_HDR_LEN;
        let mut postings: Vec<u64> = (0..n_post).map(|i| rd64(&raw, p_off + i * 8)).collect();
        if !postings.windows(2).all(|w| w[0] < w[1]) {
            postings.sort_unstable();
            postings.dedup();
        }
        pos += rec_len;
        prev_hash = Some(hash);
        expect_blk += 1;
        ram.push_ram(
            Arc::new(TipBlock {
                bref: BlockRef { number: bnum, hash, parent_hash, miner, timestamp },
                tx_count,
                has_traces: (flags & WAL_FLAG_TRACED) != 0,
                postings,
            }),
            pos as u64,
        );
    }
    let torn = (pos as u64) < raw.len() as u64;
    let file_opt = if writable {
        let mut f = OpenOptions::new().read(true).write(true).open(path)?;
        f.seek(SeekFrom::Start(pos as u64))?;
        Some(f)
    } else {
        None
    };
    Ok((ram, file_opt, pos as u64, torn))
}

/// Writes a brand-new `live.<id>.log` with header + `blocks` + `sync_all` + `sync_dir`.
/// Automatically deletes the partial file on any error so callers cannot leak orphan live logs.
fn write_new_live_log<'a>(
    dir: &Path,
    id: u64,
    first_block: u64,
    blocks: impl Iterator<Item = &'a TipBlock>,
    failpoint: &str,
) -> io::Result<(File, u64, VecDeque<u64>)> {
    check_failpoint(failpoint)?;
    let path = live_log_path(dir, id);
    let res: io::Result<(File, u64, VecDeque<u64>)> = (|| {
        let mut f = OpenOptions::new()
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(&path)?;
        let mut buf = Vec::with_capacity(64 * 1024);
        buf.extend_from_slice(WAL_MAGIC);
        buf.extend_from_slice(&first_block.to_le_bytes());
        let mut end_offs = VecDeque::new();
        for blk in blocks {
            encode_live_record(blk, &mut buf)?;
            end_offs.push_back(buf.len() as u64);
        }
        f.write_all(&buf)?;
        f.sync_all()?;
        sync_dir(dir)?;
        Ok((f, buf.len() as u64, end_offs))
    })();
    if res.is_err() {
        let _ = fs::remove_file(&path);
    }
    res
}

// --- Garbage Collection (strictly recognized index files only) ---

fn parse_recognized_gen(name: &str) -> Option<(bool, u64)> {
    // `seg.<id>.{dir,arena,fuse,blk}[.tmp]`
    if let Some(rest) = name.strip_prefix("seg.") {
        let dot = rest.find('.')?;
        let id: u64 = rest[..dot].parse().ok()?;
        let ext = &rest[dot + 1..];
        if matches!(
            ext,
            "dir" | "arena" | "fuse" | "blk" | "dir.tmp" | "arena.tmp" | "fuse.tmp" | "blk.tmp"
        ) {
            return Some((false, id));
        }
    }
    // `live.<id>.log`
    if let Some(rest) = name.strip_prefix("live.")
        && let Some(num) = rest.strip_suffix(".log")
        && let Ok(id) = num.parse::<u64>()
    {
        return Some((true, id));
    }
    None
}

fn remove_gen(dir: &Path, is_live: bool, g: u64) {
    if is_live {
        let _ = fs::remove_file(live_log_path(dir, g));
    } else {
        HistorySegment::remove_files(dir, g);
    }
}

fn remove_gens(dir: &Path, gens: &[(bool, u64)]) {
    for &(is_live, g) in gens {
        remove_gen(dir, is_live, g);
    }
}

fn opt_live_obsolete(old_live_gen: u64) -> Vec<(bool, u64)> {
    (old_live_gen > 0).then_some((true, old_live_gen)).into_iter().collect()
}

pub fn gc_orphans(dir: &Path, live_gen: u64, seg_gens: &[u64]) {
    let keep_segs: HashSet<u64> = seg_gens.iter().copied().collect();
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else { continue };
        if name == "MANIFEST.tmp" {
            let _ = fs::remove_file(entry.path());
            continue;
        }
        if let Some((is_live, id)) = parse_recognized_gen(name) {
            let keep = if is_live {
                id == live_gen && live_gen > 0
            } else {
                keep_segs.contains(&id) && !name.ends_with(".tmp")
            };
            if !keep {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

// --- Compaction Policy ---

#[derive(Clone, Copy, Debug)]
pub struct TieredConfig {
    pub max_seg_bytes: u64,
    pub max_seg_txs: u64,
    pub compact_fanin: usize,
}

impl Default for TieredConfig {
    fn default() -> Self {
        Self {
            max_seg_bytes: DEFAULT_MAX_SEG_BYTES,
            max_seg_txs: DEFAULT_MAX_SEG_TXS,
            compact_fanin: DEFAULT_COMPACT_FANIN,
        }
    }
}

/// Generic 4x size band for tiered compaction (0:<16M, 1:16-64M, 2:64-256M, 3:256M-1G, 4:1-4G, 5:4-16G, u8::MAX:frozen).
#[inline]
fn size_band(bytes: u64, max_seg_bytes: u64) -> u8 {
    if bytes >= max_seg_bytes {
        return u8::MAX;
    }
    let m = (bytes >> 20).max(1);
    let log2 = 63 - m.leading_zeros();
    (log2.saturating_sub(2) >> 1) as u8
}

/// Picks adjacent segments to compact while keeping write amplification low (~1.6-2x) and
/// preventing tiny segments from getting stranded between larger segments:
///   1. Universal absorption: if a smaller segment sits strictly left of a >=2x larger unfrozen segment,
///      absorb the stranded small run into that larger neighbor (up to `fanin`, within `max_seg_bytes`/`max_seg_txs`).
///   2. Same-band fan-in: merge `fanin` (down to 2 if caps reached) adjacent segments in the same size band.
pub fn pick_compact_group(
    segs: &[Arc<HistorySegment>],
    cfg: TieredConfig,
) -> Option<(usize, Vec<Arc<HistorySegment>>)> {
    let fanin = cfg.compact_fanin.max(2);
    // 1. Absorb small segments stranded to the left of a >= 2x larger unfrozen segment (same flags only!).
    for i in 0..segs.len().saturating_sub(1) {
        if segs[i].flags != segs[i + 1].flags {
            continue;
        }
        let flags = segs[i].flags;
        let a = segs[i].total_bytes();
        let b = segs[i + 1].total_bytes();
        if a * 2 < b && b < cfg.max_seg_bytes {
            let mut l = i;
            let mut sum_b = a + b;
            let mut sum_t = segs[i].total_txs as u64 + segs[i + 1].total_txs as u64;
            if sum_b > cfg.max_seg_bytes || sum_t > cfg.max_seg_txs {
                continue;
            }
            while l > 0 && (i + 2 - l) < fanin {
                if segs[l - 1].flags != flags {
                    break;
                }
                let pb = segs[l - 1].total_bytes();
                let pt = segs[l - 1].total_txs as u64;
                if pb * 2 < b && sum_b + pb <= cfg.max_seg_bytes && sum_t + pt <= cfg.max_seg_txs {
                    l -= 1;
                    sum_b += pb;
                    sum_t += pt;
                } else {
                    break;
                }
            }
            return Some((l, segs[l..=i + 1].to_vec()));
        }
    }
    // 2. Same-band fan-in compaction (same capability flags only!).
    if segs.len() < fanin {
        return None;
    }
    for i in 0..=segs.len() - fanin {
        let band = size_band(segs[i].total_bytes(), cfg.max_seg_bytes);
        let flags = segs[i].flags;
        if band == u8::MAX {
            continue;
        }
        if !segs[i..i + fanin]
            .iter()
            .all(|s| s.flags == flags && size_band(s.total_bytes(), cfg.max_seg_bytes) == band)
        {
            continue;
        }
        // Shrink group if full `fanin` would breach max_seg_bytes or max_seg_txs.
        for k in (2..=fanin).rev() {
            let sum_bytes: u64 = segs[i..i + k].iter().map(|s| s.total_bytes()).sum();
            let sum_txs: u64 = segs[i..i + k].iter().map(|s| s.total_txs as u64).sum();
            if sum_bytes <= cfg.max_seg_bytes && sum_txs <= cfg.max_seg_txs {
                return Some((i, segs[i..i + k].to_vec()));
            }
        }
    }
    None
}

// --- Unified Single-Commit TieredStore ---

pub struct TieredStore {
    pub dir: PathBuf,
    /// Lowest block owned by this store (`0` for genesis, or `--from-block N`).
    pub start_block: u64,
    /// Optional known canonical `(block, hash)` anchor for either `start_block - 1` (partial chain)
    /// or the last hashless CDN segment's `hi_block`.
    pub anchor: Option<(u64, [u8; 32])>,
    pub cfg: TieredConfig,
    pub next_gen: u64,
    pub live_gen: u64,
    pub segs: Vec<Arc<HistorySegment>>,
    pub live: LiveRam,
    live_file: Option<File>,
    live_len: u64,
    /// True if a prior live append failed mid-write/sync -> healed by rotating to a fresh `live.<new_gen>.log` via MANIFEST (zero in-place truncate!).
    pub live_tail_torn: bool,
    /// True if a `MANIFEST` rename succeeded but `sync_dir` failed — must sync dir before deleting old files or writing new manifests.
    pub manifest_dir_dirty: bool,
    pending_gc_gens: Vec<(bool, u64)>, // (is_live, id) awaiting durable sync_dir before deletion
    _lock: Option<DirLock>,
}

impl TieredStore {
    pub fn open(
        dir: &Path,
        start_block: u64,
        anchor: Option<(u64, [u8; 32])>,
        cfg: TieredConfig,
    ) -> io::Result<Self> {
        Self::open_with_mode(dir, start_block, anchor, cfg, true)
    }

    /// Opens an existing store strictly read-only: NEVER creates directories, acquires write locks,
    /// syncs directories, opens live logs for writing, or deletes uncommitted/orphan files!
    /// Retries briefly on transient `NotFound` in case a concurrent writer just rotated `MANIFEST`.
    pub fn open_readonly(
        dir: &Path,
        start_block: u64,
        anchor: Option<(u64, [u8; 32])>,
        cfg: TieredConfig,
    ) -> io::Result<Self> {
        let mut last_err = None;
        for _ in 0..3 {
            match Self::open_with_mode(dir, start_block, anchor, cfg, false) {
                Ok(st) => return Ok(st),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap())
    }

    fn open_with_mode(
        dir: &Path,
        start_block: u64,
        anchor: Option<(u64, [u8; 32])>,
        cfg: TieredConfig,
        writable: bool,
    ) -> io::Result<Self> {
        let lock = if writable {
            fs::create_dir_all(dir)?;
            Some(DirLock::try_acquire(&dir.join(".lock"))?)
        } else {
            None
        };
        let saved = super::load_anchor(dir)?;
        if let (Some(pin), Some(disk)) = (anchor, saved)
            && pin != disk
        {
            return Err(bad("provided anchor conflicts with anchor.json"));
        }
        let anchor = saved.or(anchor);
        let m = if writable || dir.exists() {
            Manifest::load(dir)?.unwrap_or_else(Manifest::empty)
        } else {
            Manifest::empty()
        };
        let mut segs = Vec::with_capacity(m.seg_gens.len());
        let mut expect_lo = start_block;
        let mut prev_hash = if start_block == 0 {
            Some([0u8; 32])
        } else {
            anchor.filter(|(b, _)| *b == start_block - 1).map(|(_, h)| h)
        };
        let mut seen_hashed = false;
        let mut boundary = None;
        for &g in &m.seg_gens {
            let seg = HistorySegment::open(dir, g, false)?;
            if seg.hi_hash == [0u8; 32] {
                boundary = Some(seg.hi_block);
                if seen_hashed {
                    return Err(bad(format!("MANIFEST has hashless seg.{g:06} after a hashed segment")));
                }
            } else {
                seen_hashed = true;
            }
            if seg.lo_block != expect_lo {
                return Err(bad(format!(
                    "MANIFEST gap/overlap: expected block {expect_lo}, got seg.{g:06} ({}..={})",
                    seg.lo_block, seg.hi_block
                )));
            }
            if let (Some(first_ref), Some(ph)) = (seg.block_ref(seg.lo_block), prev_hash)
                && first_ref.parent_hash != ph
            {
                return Err(bad(format!("MANIFEST chain mismatch at block {}", seg.lo_block)));
            }
            prev_hash = if seg.hi_hash != [0u8; 32] {
                Some(seg.hi_hash)
            } else {
                anchor.filter(|(b, _)| *b == seg.hi_block).map(|(_, h)| h)
            };
            expect_lo = seg.hi_block + 1;
            segs.push(seg);
        }
        if let (Some(last), Some((block, _))) = (boundary, anchor)
            && block != last
        {
            return Err(bad("anchor does not match the snapshot boundary"));
        }
        let (live, live_file, live_len, live_tail_torn) = if m.live_gen > 0 {
            open_and_replay_live_log(&live_log_path(dir, m.live_gen), expect_lo, prev_hash, writable)?
        } else {
            (LiveRam::new(), None, 0, false)
        };
        if writable {
            sync_dir(dir)?;
            gc_orphans(dir, m.live_gen, &m.seg_gens);
        }
        Ok(Self {
            dir: dir.to_path_buf(),
            start_block,
            anchor,
            cfg,
            next_gen: m.next_gen,
            live_gen: m.live_gen,
            segs,
            live,
            live_file,
            live_len,
            live_tail_torn,
            manifest_dir_dirty: false,
            pending_gc_gens: Vec::new(),
            _lock: lock,
        })
    }

    fn require_writable(&self) -> io::Result<()> {
        if self._lock.is_none() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "cannot mutate read-only TieredStore",
            ));
        }
        Ok(())
    }

    pub fn seg_next_lo(&self) -> u64 {
        self.segs
            .last()
            .map_or(self.start_block, |s| s.hi_block + 1)
    }

    pub fn synced_hi(&self) -> Option<u64> {
        self.live
            .hi_block()
            .or_else(|| self.segs.last().map(|s| s.hi_block))
    }

    pub fn next_block(&self) -> u64 {
        self.synced_hi().map_or(self.start_block, |h| h + 1)
    }

    pub fn block_ref(&self, blk: u64) -> Option<BlockRef> {
        if let Some(b) = self.live.get_block(blk) {
            return Some(b.bref);
        }
        let idx = self.segs.partition_point(|s| s.hi_block < blk);
        self.segs.get(idx).and_then(|s| s.block_ref(blk))
    }

    /// Expected `parent_hash` for `next_blk` (handles genesis `0`, live RAM, sealed segments, and anchor).
    pub fn expected_parent_hash(&self, next_blk: u64) -> Option<[u8; 32]> {
        if next_blk == 0 {
            return Some([0u8; 32]);
        }
        let prev = next_blk - 1;
        if let Some(b) = self.live.get_block(prev) {
            return Some(b.bref.hash);
        }
        let idx = self.segs.partition_point(|s| s.hi_block < prev);
        if let Some(s) = self.segs.get(idx)
            && prev >= s.lo_block
        {
            if prev == s.hi_block && s.hi_hash != [0u8; 32] {
                return Some(s.hi_hash);
            }
            if let Some(r) = s.block_ref(prev) {
                return Some(r.hash);
            }
        }
        self.anchor.filter(|(b, _)| *b == prev).map(|(_, h)| h)
    }

    pub fn alloc_gen(&mut self) -> u64 {
        let g = self.next_gen;
        self.next_gen += 1;
        g
    }

    pub(crate) fn flush_dirty_dir(&mut self) -> io::Result<()> {
        if !self.manifest_dir_dirty {
            return Ok(());
        }
        check_failpoint("manifest.syncdir")?;
        sync_dir(&self.dir)?;
        self.manifest_dir_dirty = false;
        let pending = std::mem::take(&mut self.pending_gc_gens);
        remove_gens(&self.dir, &pending);
        Ok(())
    }

    fn publish_manifest<R>(
        &mut self,
        next_gen: u64,
        new_live_gen: u64,
        seg_gens: Vec<u64>,
        obsolete: Vec<(bool, u64)>,
        on_apply: impl FnOnce(&mut Self) -> R,
        on_abort: impl FnOnce(&Path),
    ) -> io::Result<R> {
        let lock = self._lock.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::PermissionDenied, "cannot publish MANIFEST on read-only TieredStore")
        })?;
        let m = Manifest { next_gen, live_gen: new_live_gen, seg_gens };
        match m.save_atomic(&self.dir, lock) {
            ManifestCommit::Durable => {
                let ret = on_apply(self);
                remove_gens(&self.dir, &obsolete);
                Ok(ret)
            }
            ManifestCommit::RenamedDirDirty(e) => {
                let _ = on_apply(self);
                self.manifest_dir_dirty = true;
                self.pending_gc_gens.extend(obsolete);
                Err(e)
            }
            ManifestCommit::FailedBeforeRename(e) => {
                on_abort(&self.dir);
                Err(e)
            }
        }
    }

    fn set_live_state(&mut self, next_gen: u64, live_gen: u64, file: Option<File>, len: u64) {
        self.next_gen = next_gen;
        self.live_gen = live_gen;
        self.live_file = file;
        self.live_len = len;
        self.live_tail_torn = false;
    }

    fn rotate_live_log<'a>(
        dir: &Path,
        next_gen: &mut u64,
        first_blk: u64,
        non_empty: bool,
        blocks: impl Iterator<Item = &'a TipBlock>,
        failpoint: &str,
    ) -> io::Result<(u64, Option<File>, u64, VecDeque<u64>)> {
        if !non_empty {
            return Ok((0, None, 0, VecDeque::new()));
        }
        let lg = *next_gen;
        *next_gen += 1;
        let (f, len, offs) = write_new_live_log(dir, lg, first_blk, blocks, failpoint)?;
        Ok((lg, Some(f), len, offs))
    }

    fn seg_ids(&self) -> Vec<u64> {
        self.segs.iter().map(|s| s.id).collect()
    }

    /// Rotate a torn live log to a clean fresh `live.<new_gen>.log` via ONE atomic `MANIFEST` commit.
    fn heal_torn_live(&mut self) -> io::Result<()> {
        if !self.live_tail_torn || self.live_gen == 0 {
            self.live_tail_torn = false;
            return Ok(());
        }
        let old_live_gen = self.live_gen;
        let mut next_gen = self.next_gen;
        let (new_lg, file, end_len, end_offs) = Self::rotate_live_log(
            &self.dir,
            &mut next_gen,
            self.seg_next_lo(),
            true,
            self.live.blocks.iter().map(|b| b.as_ref()),
            "live.heal.write",
        )?;
        let seg_gens = self.seg_ids();
        self.publish_manifest(
            next_gen,
            new_lg,
            seg_gens,
            vec![(true, old_live_gen)],
            |s| {
                s.set_live_state(next_gen, new_lg, file, end_len);
                s.live.end_offs = end_offs;
            },
            |dir| remove_gen(dir, true, new_lg),
        )
    }

    /// Append one block to the append-only live log (`live.<id>.log`) + RAM index.
    pub fn append_block(&mut self, blk: TipBlock) -> Result<(), String> {
        self.require_writable().map_err(|e| e.to_string())?;
        self.flush_dirty_dir().map_err(|e| e.to_string())?;
        self.heal_torn_live().map_err(|e| e.to_string())?;
        let (expect_num, num) = (self.next_block(), blk.bref.number);
        if num != expect_num {
            return Err(format!("expected block {expect_num}, got {num}"));
        }
        if let Some(exp) = self.expected_parent_hash(num)
            && blk.bref.parent_hash != exp
        {
            return Err(format!("reorg at block {num}"));
        }
        if self.live_gen == 0 {
            let mut next_gen = self.next_gen;
            let (new_lg, file, end_len, end_offs) = Self::rotate_live_log(
                &self.dir,
                &mut next_gen,
                self.seg_next_lo(),
                true,
                std::iter::once(&blk),
                "live.write",
            )
            .map_err(|e| e.to_string())?;
            let seg_gens = self.seg_ids();
            return self
                .publish_manifest(
                    next_gen,
                    new_lg,
                    seg_gens,
                    Vec::new(),
                    |s| {
                        s.set_live_state(next_gen, new_lg, file, end_len);
                        s.live.push_ram(Arc::new(blk), end_offs[0]);
                    },
                    |dir| remove_gen(dir, true, new_lg),
                )
                .map_err(|e| e.to_string());
        }
        let mut rec = Vec::with_capacity(WAL_BLOCK_HDR_LEN + blk.postings.len() * 8 + 4);
        encode_live_record(&blk, &mut rec).map_err(|e| e.to_string())?;
        let old_len = self.live_len;
        let new_len = old_len + rec.len() as u64;
        let f = self.live_file.as_mut().unwrap();
        let write_res = (|| -> io::Result<()> {
            check_failpoint("live.write")?;
            f.seek(SeekFrom::Start(old_len))?;
            f.write_all(&rec)?;
            check_failpoint("live.sync")?;
            f.sync_all()
        })();
        if let Err(e) = write_res {
            self.live_tail_torn = true;
            return Err(e.to_string());
        }
        self.live_len = new_len;
        self.live.push_ram(Arc::new(blk), new_len);
        Ok(())
    }

    #[cfg(test)]
    pub fn commit_seal_prefix(&mut self, seg: Arc<HistorySegment>, n_blocks: usize) -> io::Result<bool> {
        self.commit_seal_prefix_batch(vec![seg], n_blocks)
    }

    /// Commits one or more contiguous pre-built sealed segments covering the oldest `n_blocks` of `self.live`
    /// in ONE atomic `MANIFEST` rename + AT MOST ONE rotated `live.<new_gen>.log` for the unfinalized tail.
    pub fn commit_seal_prefix_batch(
        &mut self,
        segs: Vec<Arc<HistorySegment>>,
        n_blocks: usize,
    ) -> io::Result<bool> {
        let cleanup = |dir: &Path, list: &[Arc<HistorySegment>]| {
            for s in list {
                HistorySegment::remove_files(dir, s.id);
            }
        };
        if let Err(e) = self.require_writable().and_then(|()| self.flush_dirty_dir()) {
            cleanup(&self.dir, &segs);
            return Err(e);
        }
        if segs.is_empty() || n_blocks == 0 {
            cleanup(&self.dir, &segs);
            return Ok(false);
        }
        let (first_lo, last_hi, last_hash) =
            (segs[0].lo_block, segs.last().unwrap().hi_block, segs.last().unwrap().hi_hash);
        let contiguous = segs.windows(2).all(|w| w[1].lo_block == w[0].hi_block + 1)
            && last_hi.saturating_sub(first_lo) + 1 == n_blocks as u64;
        if !contiguous
            || self.live.lo_block() != Some(first_lo)
            || self.live.len() < n_blocks
            || self.live.blocks[n_blocks - 1].bref.hash != last_hash
        {
            cleanup(&self.dir, &segs);
            return Ok(false);
        }
        let old_live_gen = self.live_gen;
        let max_seg_id = segs.iter().map(|s| s.id).max().unwrap_or(0);
        let mut next_gen = self.next_gen.max(max_seg_id + 1);
        let (new_lg, new_file, new_len, new_end_offs) = match Self::rotate_live_log(
            &self.dir,
            &mut next_gen,
            last_hi + 1,
            self.live.len() > n_blocks,
            self.live.blocks.iter().skip(n_blocks).map(|b| b.as_ref()),
            "live.seal.write",
        ) {
            Ok(v) => v,
            Err(e) => {
                cleanup(&self.dir, &segs);
                return Err(e);
            }
        };
        let mut next_seg_gens = self.seg_ids();
        let new_seg_ids: Vec<u64> = segs.iter().map(|s| s.id).collect();
        next_seg_gens.extend(&new_seg_ids);
        self.publish_manifest(
            next_gen,
            new_lg,
            next_seg_gens,
            opt_live_obsolete(old_live_gen),
            |s| {
                s.set_live_state(next_gen, new_lg, new_file, new_len);
                s.segs.extend(segs);
                s.live.pop_front_n(n_blocks, new_end_offs);
                true
            },
            |dir| {
                if new_lg > 0 {
                    remove_gen(dir, true, new_lg);
                }
                for id in new_seg_ids {
                    HistorySegment::remove_files(dir, id);
                }
            },
        )
    }

    /// Commits a pre-built bulk-catchup sealed segment when `self.live` is empty.
    pub fn commit_sealed_batch(&mut self, seg: Arc<HistorySegment>) -> io::Result<()> {
        if let Err(e) = self.require_writable().and_then(|()| self.flush_dirty_dir()) {
            HistorySegment::remove_files(&self.dir, seg.id);
            return Err(e);
        }
        let next_lo = self.seg_next_lo();
        let bad_parent = self.expected_parent_hash(next_lo).is_some_and(|exp| {
            seg.block_ref(seg.lo_block).is_some_and(|r| r.parent_hash != exp)
        });
        if !self.live.is_empty() || seg.lo_block != next_lo || bad_parent {
            HistorySegment::remove_files(&self.dir, seg.id);
            return Err(bad_in("cannot commit bulk batch: live non-empty, non-contiguous, or parent hash mismatch"));
        }
        let (old_live_gen, seg_id) = (self.live_gen, seg.id);
        let next_gen = self.next_gen.max(seg_id + 1);
        let mut next_seg_gens = self.seg_ids();
        next_seg_gens.push(seg_id);
        self.publish_manifest(
            next_gen,
            0,
            next_seg_gens,
            opt_live_obsolete(old_live_gen),
            |s| {
                s.set_live_state(next_gen, 0, None, 0);
                s.segs.push(seg);
            },
            |dir| HistorySegment::remove_files(dir, seg_id),
        )
    }

    /// Commits a pre-merged replacement segment for `segs[idx_start .. idx_start + count]`.
    pub fn commit_compact(
        &mut self,
        idx_start: usize,
        old_gens: &[u64],
        merged: Arc<HistorySegment>,
    ) -> io::Result<bool> {
        if let Err(e) = self.require_writable().and_then(|()| self.flush_dirty_dir()) {
            HistorySegment::remove_files(&self.dir, merged.id);
            return Err(e);
        }
        let count = old_gens.len();
        if self.segs.len() < idx_start + count
            || self.segs[idx_start..idx_start + count].iter().zip(old_gens).any(|(s, &g)| s.id != g)
        {
            HistorySegment::remove_files(&self.dir, merged.id);
            return Ok(false);
        }
        let merged_id = merged.id;
        let next_gen = self.next_gen.max(merged_id + 1);
        let mut next_seg_gens = Vec::with_capacity(self.segs.len() - count + 1);
        next_seg_gens.extend(self.segs[..idx_start].iter().map(|s| s.id));
        next_seg_gens.push(merged_id);
        next_seg_gens.extend(self.segs[idx_start + count..].iter().map(|s| s.id));
        let obsolete: Vec<(bool, u64)> = old_gens.iter().map(|&g| (false, g)).collect();
        self.publish_manifest(
            next_gen,
            self.live_gen,
            next_seg_gens,
            obsolete,
            |s| {
                s.next_gen = next_gen;
                s.segs.splice(idx_start..idx_start + count, std::iter::once(merged));
                true
            },
            |dir| HistorySegment::remove_files(dir, merged_id),
        )
    }

    /// Roll back to `keep_blk` (`Some(k)` keeps `start_block..=k`; `None` clears all blocks)
    /// with ZERO in-place file truncation (matches `TieredIndex.tla` 1-to-1!).
    pub fn rollback_to(&mut self, keep_blk: Option<u64>) -> io::Result<usize> {
        self.require_writable()?;
        self.flush_dirty_dir()?;
        let shallow = match (keep_blk, self.segs.last().map(|s| s.hi_block)) {
            (Some(k), Some(sh)) => k >= sh,
            (Some(k), None) => k >= self.start_block,
            (None, None) => true,
            (None, Some(_)) => false,
        };
        let old_live_gen = self.live_gen;
        if shallow {
            if self.live.is_empty()
                || keep_blk.is_some_and(|k| self.live.hi_block().is_some_and(|h| h <= k))
            {
                return Ok(0);
            }
            let keep_count = keep_blk.map_or(0, |k| {
                self.live.blocks.iter().take_while(|b| b.bref.number <= k).count()
            });
            let mut next_gen = self.next_gen;
            let (new_lg, new_file, new_len, new_end_offs) = Self::rotate_live_log(
                &self.dir,
                &mut next_gen,
                self.seg_next_lo(),
                keep_count > 0,
                self.live.blocks.iter().take(keep_count).map(|b| b.as_ref()),
                "live.rollback.write",
            )?;
            let seg_gens = self.seg_ids();
            return self.publish_manifest(
                next_gen,
                new_lg,
                seg_gens,
                opt_live_obsolete(old_live_gen),
                |s| {
                    s.set_live_state(next_gen, new_lg, new_file, new_len);
                    let popped = if let Some(k) = keep_blk {
                        s.live.rollback_ram(k)
                    } else {
                        let n = s.live.len();
                        s.live.clear();
                        n
                    };
                    s.live.end_offs = new_end_offs;
                    popped
                },
                |dir| if new_lg > 0 { remove_gen(dir, true, new_lg); },
            );
        }
        let keep_segs = keep_blk.map_or(0, |k| self.segs.partition_point(|s| s.hi_block <= k));
        let next_seg_gens: Vec<u64> = self.segs[..keep_segs].iter().map(|s| s.id).collect();
        let mut obsolete: Vec<(bool, u64)> = self.segs[keep_segs..].iter().map(|s| (false, s.id)).collect();
        obsolete.extend(opt_live_obsolete(old_live_gen));
        let next_gen = self.next_gen;
        self.publish_manifest(
            next_gen,
            0,
            next_seg_gens,
            obsolete,
            |s| {
                let mut popped = s.live.len();
                s.live.clear();
                s.set_live_state(next_gen, 0, None, 0);
                while s.segs.len() > keep_segs {
                    popped += s.segs.pop().unwrap().num_blocks();
                }
                popped
            },
            |_| {},
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::hash::wyhash64;

    fn mk_tip(num: u64, branch: u8, prev_branch: u8, tx_count: u32, pairs: &[(u32, u64)]) -> TipBlock {
        let mut hash = [0u8; 32];
        hash[0] = (num & 0xff) as u8;
        hash[1] = ((num >> 8) & 0xff) as u8;
        hash[31] = branch;
        let mut parent_hash = [0u8; 32];
        parent_hash[0] = (num.saturating_sub(1) & 0xff) as u8;
        parent_hash[1] = ((num.saturating_sub(1) >> 8) & 0xff) as u8;
        parent_hash[31] = prev_branch;
        let mut miner = [0u8; 20];
        miner[19] = 0xaa;
        let mut postings: Vec<u64> = pairs
            .iter()
            .map(|&(ti, h)| ((ti as u64) << 42) | (h & H42_MASK))
            .collect();
        postings.sort_unstable();
        postings.dedup();
        TipBlock {
            bref: BlockRef {
                number: num,
                hash,
                parent_hash,
                miner,
                timestamp: 1_700_000_000 + num * 12,
            },
            tx_count,
            has_traces: num % 7 != 0,
            postings,
        }
    }

    fn base_hash(num: u64, branch: u8) -> [u8; 32] {
        let mut h = [0u8; 32];
        h[0] = (num & 0xff) as u8;
        h[1] = ((num >> 8) & 0xff) as u8;
        h[31] = branch;
        h
    }

    fn k_hash(id: u64) -> u64 {
        wyhash64(&id.to_le_bytes(), 0x1234_5678) & H42_MASK
    }

    #[test]
    fn hist_clause_cursor_differential_fuzz() {
        let dir = PathBuf::from(format!("target/test_tiered_fuzz_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        // Build 400 blocks with 10 txs/block (4,000 txs total) covering Inline1, Inline2, Flat (<=128), and Chunked (>128, up to 30+ chunks)!
        let mut truth: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut blocks = Vec::new();
        let mut gtx = 0u32;
        for b in 1..=400u64 {
            let mut pairs = Vec::new();
            for ti in 0..10u32 {
                let id = gtx;
                gtx += 1;
                // Key 0: every tx (4000 postings = 32 chunks)
                // Key 1: every 2nd tx (2000 postings = 16 chunks)
                // Key 2: every 3rd tx (1334 postings = 11 chunks)
                // Key 3: every 17th tx (236 postings = 2 chunks)
                // Key 4: every 40th tx (100 postings = Flat)
                // Key 5: Inline2 (tx 50, tx 120 -> delta = 70 <= 127)
                // Key 6: 2 postings with delta > 127 (tx 50, tx 500 -> Flat)
                // Key 7: Inline1 (tx 777)
                // Key 8: sparse clusters (id in 200..260 or 2500..2560)
                let mut emit = |kid: u64| {
                    let h = k_hash(kid);
                    pairs.push((ti, h));
                    truth.entry(h).or_default().push(id);
                };
                emit(0);
                if id % 2 == 0 {
                    emit(1);
                }
                if id % 3 == 0 {
                    emit(2);
                }
                if id % 17 == 0 {
                    emit(3);
                }
                if id % 40 == 0 {
                    emit(4);
                }
                if id == 50 || id == 120 {
                    emit(5);
                }
                if id == 50 || id == 500 {
                    emit(6);
                }
                if id == 777 {
                    emit(7);
                }
                if (200..260).contains(&id) || (2500..2560).contains(&id) {
                    emit(8);
                }
            }
            blocks.push(Arc::new(mk_tip(b, 1, 1, 10, &pairs)));
        }

        let seg = HistorySegment::build_from_blocks(&dir, 1, &blocks, true).unwrap();
        seg.verify_integrity().unwrap();

        // Verify encoding kinds hit Inline1, Inline2, Flat, and Chunked!
        assert!(matches!(seg.lookup_hash(k_hash(7)), HistSlice::Inline1(777)));
        assert!(matches!(seg.lookup_hash(k_hash(5)), HistSlice::Inline2(50, 120)));
        assert!(matches!(seg.lookup_hash(k_hash(4)), HistSlice::Flat { cnt: 100, .. }));
        assert!(matches!(seg.lookup_hash(k_hash(0)), HistSlice::Chunked { total_count: 4000, .. }));

        let eval_truth = |clauses: &[Vec<u64>], lo_blk: u64, hi_blk: u64, desc: bool| -> Vec<u32> {
            let Some((lo_tx, hi_tx)) = seg.range_tx_bounds(lo_blk, hi_blk) else {
                return Vec::new();
            };
            let mut acc: Option<Vec<u32>> = None;
            for cl in clauses {
                let mut u: Vec<u32> = Vec::new();
                for &h in cl {
                    if let Some(v) = truth.get(&h) {
                        for &x in v {
                            if x >= lo_tx && x <= hi_tx {
                                u.push(x);
                            }
                        }
                    }
                }
                u.sort_unstable();
                u.dedup();
                acc = Some(match acc {
                    None => u,
                    Some(prev) => prev.into_iter().filter(|x| u.binary_search(x).is_ok()).collect(),
                });
            }
            let mut res = acc.unwrap_or_default();
            if desc {
                res.reverse();
            }
            res
        };

        let test_queries: Vec<Vec<Vec<u64>>> = vec![
            vec![vec![k_hash(0)]],
            vec![vec![k_hash(5)]],
            vec![vec![k_hash(6)]],
            vec![vec![k_hash(7)]],
            vec![vec![k_hash(9999)]], // missing key
            vec![vec![k_hash(1), k_hash(2)]], // big OR big
            vec![vec![k_hash(5), k_hash(7), k_hash(9999)]], // small OR missing
            vec![vec![k_hash(1)], vec![k_hash(2)]], // big AND big
            vec![vec![k_hash(0)], vec![k_hash(3)], vec![k_hash(8)]], // 3-way AND with gaps
            vec![vec![k_hash(1), k_hash(3)], vec![k_hash(2), k_hash(8)]], // (OR) AND (OR)
            vec![vec![k_hash(4)], vec![k_hash(2)]], // Flat AND Chunked
            vec![vec![k_hash(5)], vec![k_hash(1)]], // Inline2 AND Chunked
            vec![vec![k_hash(7)], vec![k_hash(0)]], // Inline1 AND Chunked
            vec![vec![k_hash(7)], vec![k_hash(1)]], // Inline1 (777 odd) AND even -> empty!
        ];
        let ranges = [(1, 400), (1, 1), (400, 400), (20, 35), (199, 265), (5, 13), (250, 255)];
        for q in &test_queries {
            for &(lo, hi) in &ranges {
                for desc in [false, true] {
                    let got: Vec<u32> = seg.cursor_hashes(q, lo, hi, desc).collect();
                    let want = eval_truth(q, lo, hi, desc);
                    assert_eq!(got, want, "mismatch for lo={lo} hi={hi} desc={desc}");
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_commit_seal_compact_reorg_and_failpoints() {
        let dir = PathBuf::from(format!("target/test_tiered_crash_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig {
            max_seg_bytes: 64 * 1024 * 1024,
            max_seg_txs: u32::MAX as u64,
            compact_fanin: 4,
        };
        let bh0 = base_hash(0, 1);
        let mut st = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();

        // 1. Failpoint on first live write -> zero state mutation!
        set_failpoint(Some("live.write"));
        assert!(st.append_block(mk_tip(1, 1, 1, 2, &[(0, k_hash(10))])).is_err());
        assert_eq!(st.synced_hi(), None);
        assert_eq!(st.live_gen, 0);

        // 2. Append blocks 1..=6 durably to live.000001.log
        for b in 1..=6u64 {
            st.append_block(mk_tip(b, 1, 1, 2, &[(0, k_hash(10)), (1, k_hash(b))]))
                .unwrap();
        }
        assert_eq!(st.live_gen, 1);
        assert_eq!(st.synced_hi(), Some(6));

        // 3. Failpoint on live.sync during block 7 -> marks live_tail_torn, RAM stays at 6;
        //    next write or rollback heals by rotating to a fresh live.<gen>.log (zero in-place truncate!).
        set_failpoint(Some("live.sync"));
        assert!(st.append_block(mk_tip(7, 1, 1, 2, &[(0, k_hash(77))])).is_err());
        assert_eq!(st.synced_hi(), Some(6));
        assert!(st.live_tail_torn);

        // 4. Shallow reorg rollback to block 4 rotates cleanly to fresh live.<new_gen>.log + append branch 2 for 5..=6
        assert_eq!(st.rollback_to(Some(4)).unwrap(), 2);
        assert!(!st.live_tail_torn);
        assert_eq!(st.synced_hi(), Some(4));
        let st_reopen = TieredStore::open_readonly(&dir, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(st_reopen.synced_hi(), Some(4));
        assert_eq!(st_reopen.live.len(), 4);
        drop(st_reopen);
        st.append_block(mk_tip(5, 2, 1, 2, &[(0, k_hash(99))])).unwrap();
        st.append_block(mk_tip(6, 2, 2, 2, &[(0, k_hash(99))])).unwrap();

        // 5. Seal prefix 1..=4 with failpoint on manifest.rename -> old live log STILL intact!
        let to_seal: Vec<Arc<TipBlock>> = st.live.blocks.iter().take(4).cloned().collect();
        let g = st.alloc_gen();
        let seg = HistorySegment::build_from_blocks(&dir, g, &to_seal, true).unwrap();
        set_failpoint(Some("manifest.rename"));
        assert!(st.commit_seal_prefix(seg, 4).is_err());
        assert!(st.segs.is_empty());
        assert_eq!(st.live.len(), 6);
        let check = TieredStore::open_readonly(&dir, 1, Some((0, bh0)), cfg).unwrap();
        assert!(check.segs.is_empty());
        assert_eq!(check.live.len(), 6);
        assert_eq!(check.synced_hi(), Some(6));
        drop(check);

        // 6. Seal prefix 1..=4 with failpoint on manifest.syncdir -> rename took effect, old live log PRESERVED until syncdir succeeds!
        let old_lg = st.live_gen;
        let g2 = st.alloc_gen();
        let seg2 = HistorySegment::build_from_blocks(&dir, g2, &to_seal, true).unwrap();
        set_failpoint(Some("manifest.syncdir"));
        assert!(st.commit_seal_prefix(seg2, 4).is_err());
        assert!(st.manifest_dir_dirty);
        // Old live log MUST still exist on disk because sync_dir hadn't succeeded yet!
        assert!(live_log_path(&dir, old_lg).exists());
        // Next append flushes dirty dir, cleans old live log, and succeeds!
        st.append_block(mk_tip(7, 2, 2, 2, &[(0, k_hash(99))])).unwrap();
        assert!(!st.manifest_dir_dirty);
        assert!(!live_log_path(&dir, old_lg).exists());
        assert_eq!(st.segs.len(), 1);
        assert_eq!(st.live.len(), 3); // blocks 5, 6, 7

        // 7. Reopen after restart -> exact blocks 1..=4 in seg + 5..=7 in live!
        drop(st);
        let mut st2 = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(st2.segs.len(), 1);
        assert_eq!((st2.segs[0].lo_block, st2.segs[0].hi_block), (1, 4));
        assert_eq!(st2.live.len(), 3);
        assert_eq!(st2.synced_hi(), Some(7));
        for b in 2..=7u64 {
            assert_eq!(
                st2.block_ref(b).unwrap().parent_hash,
                st2.block_ref(b - 1).unwrap().hash
            );
        }

        // 8. Seal 3 more segments (total 4 segments) and compact 4 -> 1!
        st2.append_block(mk_tip(8, 2, 2, 2, &[(0, k_hash(99)), (1, k_hash(10))]))
            .unwrap();
        let g = st2.alloc_gen();
        let s = HistorySegment::build_from_blocks(
            &dir,
            g,
            &st2.live.blocks.iter().cloned().collect::<Vec<_>>(),
            true,
        )
        .unwrap();
        assert!(st2.commit_seal_prefix(s, 4).unwrap());
        assert_eq!(st2.live_gen, 0); // drained cleanly!

        for batch in 0..2u64 {
            let b0 = 9 + batch * 4;
            let blks: Vec<Arc<TipBlock>> = (b0..b0 + 4)
                .map(|b| Arc::new(mk_tip(b, 2, 2, 2, &[(0, k_hash(10)), (1, k_hash(b))])))
                .collect();
            let g = st2.alloc_gen();
            let s = HistorySegment::build_from_blocks(&dir, g, &blks, true).unwrap();
            st2.commit_sealed_batch(s).unwrap();
        }
        assert_eq!(st2.segs.len(), 4);
        let (idx, grp) = pick_compact_group(&st2.segs, cfg).unwrap();
        assert_eq!((idx, grp.len()), (0, 4));
        let old_gens: Vec<u64> = grp.iter().map(|s| s.id).collect();
        let mg = st2.alloc_gen();
        let merged = HistorySegment::merge_many(&dir, mg, &grp).unwrap();
        merged.verify_integrity().unwrap();
        assert!(st2.commit_compact(idx, &old_gens, merged).unwrap());
        assert_eq!(st2.segs.len(), 1);
        assert_eq!((st2.segs[0].lo_block, st2.segs[0].hi_block), (1, 16));

        // Verify per-block traced_bits survived compaction (block 7 & 14 were untraced, all others traced)!
        assert!(st2.segs[0].all_traced_in(1, 6));
        assert!(!st2.segs[0].all_traced_in(1, 7));
        assert!(!st2.segs[0].is_block_traced(7));
        assert!(!st2.segs[0].is_block_traced(14));
        assert!(st2.segs[0].all_traced_in(8, 13));

        // Verify key k_hash(10) present across blocks 1..=4, 8, 9..=16 (block 10 has BOTH tx0 & tx1 = k_hash(10))!
        let hits: Vec<u64> = st2.segs[0]
            .cursor_hashes(&[vec![k_hash(10)]], 1, 16, false)
            .map(|id| st2.segs[0].local_tx_to_block(id).unwrap().0)
            .collect();
        assert_eq!(hits, vec![1, 2, 3, 4, 8, 9, 10, 10, 11, 12, 13, 14, 15, 16]);

        // Verify deep rollback clears sealed segment atomically!
        assert_eq!(st2.rollback_to(Some(0)).unwrap(), 16);
        assert!(st2.segs.is_empty());
        assert_eq!(st2.synced_hi(), None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_many_chunked_zero_copy_and_torn_live_log_recovery() {
        let dir = PathBuf::from(format!("target/test_tiered_merge_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = TieredConfig::default();
        let bh0 = base_hash(0, 1);

        // Build 4 segments x 30 blocks x 10 txs = 1,200 txs (every segment crosses SUBBLOCK_LEN=128!).
        let mut truth: HashMap<u64, Vec<u32>> = HashMap::new();
        let mut segs = Vec::new();
        let mut gtx = 0u32;
        for si in 0..4u64 {
            let mut blks = Vec::new();
            for bi in 0..30u64 {
                let bnum = si * 30 + bi + 1;
                let mut pairs = Vec::new();
                for ti in 0..10u32 {
                    let id = gtx;
                    gtx += 1;
                    let mut emit = |kid: u64| {
                        let h = k_hash(kid);
                        pairs.push((ti, h));
                        truth.entry(h).or_default().push(id);
                    };
                    // Key 1: in ALL 4 segs (tests append_slice_zero_copy across full + partial chunks!)
                    emit(1);
                    // Key 2: ONLY in seg 0 (tests copy_slice_raw!)
                    if si == 0 {
                        emit(2);
                    }
                    // Key 3: ONLY in seg 2 (tests copy_slice_shifted on Chunked!)
                    if si == 2 {
                        emit(3);
                    }
                    // Key 4: in seg 1 & seg 3 only (tests multi-seg non-zero merge!)
                    if si == 1 || si == 3 {
                        emit(4);
                    }
                    // Key 5: Inline2 in seg 2 only (tests copy_slice_shifted Inline2!)
                    if id == 605 || id == 610 {
                        emit(5);
                    }
                    // Key 6: Flat in seg 0 + Flat in seg 1 staying <= 128 (tests zero-decode Flat append!)
                    if (si == 0 || si == 1) && id % 10 == 0 {
                        emit(6);
                    }
                }
                blks.push(Arc::new(mk_tip(bnum, 1, 1, 10, &pairs)));
            }
            segs.push(HistorySegment::build_from_blocks(&dir, si + 1, &blks, true).unwrap());
        }

        let merged = HistorySegment::merge_many(&dir, 10, &segs).unwrap();
        merged.verify_integrity().unwrap();
        for kid in 1..=6u64 {
            let h = k_hash(kid);
            let want = truth.get(&h).cloned().unwrap_or_default();
            let got_asc: Vec<u32> = merged.cursor_hashes(&[vec![h]], 1, 120, false).collect();
            assert_eq!(got_asc, want, "ASC mismatch for key {kid}");
            let mut want_desc = want.clone();
            want_desc.reverse();
            let got_desc: Vec<u32> = merged.cursor_hashes(&[vec![h]], 1, 120, true).collect();
            assert_eq!(got_desc, want_desc, "DESC mismatch for key {kid}");
        }

        // Flip 1 byte in merged .arena and verify both verify_integrity() AND fresh open() catch corruption!
        {
            let mut raw = fs::read(&merged.arena_path).unwrap();
            raw[0] ^= 0x01;
            fs::write(&merged.arena_path, &raw).unwrap();
            assert!(merged.verify_integrity().is_err());
            assert!(HistorySegment::open(&dir, 10, true).is_err());
        }

        // Torn live log tail recovery: append 3 valid blocks, then append garbage bytes -> open truncates tail cleanly!
        let dir2 = PathBuf::from(format!("target/test_tiered_torn_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir2);
        {
            let mut st = TieredStore::open(&dir2, 1, Some((0, bh0)), cfg).unwrap();
            for b in 1..=3u64 {
                st.append_block(mk_tip(b, 1, 1, 1, &[(0, k_hash(b))])).unwrap();
            }
            let lp = live_log_path(&dir2, st.live_gen);
            let mut f = OpenOptions::new().append(true).open(&lp).unwrap();
            f.write_all(&[1u8, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 99, 88, 77]).unwrap();
            f.sync_all().unwrap();
        }
        let mut st_rec = TieredStore::open(&dir2, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(st_rec.synced_hi(), Some(3));
        assert_eq!(st_rec.live.len(), 3);
        assert!(st_rec.live_tail_torn, "reopened torn log must mark live_tail_torn without in-place truncate");
        let torn_gen = st_rec.live_gen;
        // Next append heals via zero-truncate rotation to a fresh live.<new_gen>.log!
        st_rec.append_block(mk_tip(4, 1, 1, 1, &[(0, k_hash(4))])).unwrap();
        assert!(!st_rec.live_tail_torn);
        assert_ne!(st_rec.live_gen, torn_gen);
        drop(st_rec);
        let st_rec2 = TieredStore::open(&dir2, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(st_rec2.synced_hi(), Some(4));
        assert!(!st_rec2.live_tail_torn);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn aba_reorg_during_out_of_lock_seal_must_abort() {
        let dir = PathBuf::from(format!("target/test_tiered_aba_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig::default();
        let bh0 = base_hash(0, 1);
        let mut st = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();

        // Ingest blocks 1..=3 on branch 1, snapshot prefix 1..=2 and build seg outside lock.
        for b in 1..=3u64 {
            st.append_block(mk_tip(b, 1, 1, 1, &[(0, k_hash(b))])).unwrap();
        }
        let stale_prefix: Vec<Arc<TipBlock>> = st.live.blocks.iter().take(2).cloned().collect();
        let g = st.alloc_gen();
        let stale_seg = HistorySegment::build_from_blocks(&dir, g, &stale_prefix, true).unwrap();

        // Concurrent ABA reorg: roll back block 2..=3 and re-ingest blocks 2..=3 on branch 2!
        assert_eq!(st.rollback_to(Some(1)).unwrap(), 2);
        st.append_block(mk_tip(2, 2, 1, 1, &[(0, k_hash(200))])).unwrap();
        st.append_block(mk_tip(3, 2, 2, 1, &[(0, k_hash(300))])).unwrap();

        // Committing the stale branch-1 segment MUST abort (return Ok(false)) and NEVER mix branch 1 + branch 2!
        assert!(
            !st.commit_seal_prefix(stale_seg, 2).unwrap(),
            "ABA stale branch-1 seal MUST be rejected!"
        );
        // Store must reopen cleanly on branch 2 with unbroken hash chain!
        drop(st);
        let st2 = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(st2.synced_hi(), Some(3));
        assert_eq!(
            st2.block_ref(3).unwrap().parent_hash,
            st2.block_ref(2).unwrap().hash
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_three_chunk_encodings_and_shifted_merge() {
        let dir = PathBuf::from(format!("target/test_tiered_3enc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let k_bm = k_hash(101); // dense: gap 3 -> span ~384 (< 2048) -> BITMAP
        let k_u16 = k_hash(102); // medium-dense: gap 40 -> span ~5120 (<= 65535) -> U16
        let k_dv = k_hash(103); // sparse: gap 600 -> span ~76800 (> 65535) -> VARINT
        let k_probe = k_hash(104); // driver key intersecting all three

        // Build seg 1 (1 block with 100k txs) and seg 2 (1 block with 100k txs) so seg 2 gets shifted!
        let make_block = |bnum: u64, with_keys: bool| -> Arc<TipBlock> {
            let mut pairs = Vec::new();
            if with_keys {
                for i in 0..300u32 {
                    pairs.push((i * 3, k_bm));
                    pairs.push((i * 40, k_u16));
                    if i * 600 < 100_000 {
                        pairs.push((i * 600, k_dv));
                    }
                    if i % 7 == 0 && i * 600 < 100_000 {
                        pairs.push((i * 600, k_probe));
                    }
                }
            } else {
                pairs.push((5, k_probe));
            }
            Arc::new(mk_tip(bnum, 1, 1, 100_000, &pairs))
        };

        let s1 = HistorySegment::build_from_blocks(&dir, 1, &[make_block(1, false)], true).unwrap();
        let s2 = HistorySegment::build_from_blocks(&dir, 2, &[make_block(2, true)], true).unwrap();
        let merged = HistorySegment::merge_many(&dir, 3, &[s1, s2]).unwrap();
        merged.verify_integrity().unwrap();

        // Confirm all 3 chunk encodings were actually emitted on disk!
        for (h, want_flag, label) in [
            (k_bm, CHUNK_BITMAP_BIT, "bitmap"),
            (k_u16, CHUNK_U16_BIT, "u16"),
            (k_dv, 0u32, "varint"),
        ] {
            match merged.lookup_hash(h) {
                HistSlice::Chunked { hdrs, .. } => {
                    let ch0 = read_chunk_hdr(hdrs, 0);
                    assert_eq!(ch0.count & CHUNK_LAZY_MASK, want_flag, "wrong encoding for {label}");
                }
                _ => panic!("expected Chunked for {label}"),
            }
        }

        // Verify exact ASC/DESC iteration + clipped ranges + AND intersection across all 3 encodings!
        let want_bm: Vec<u32> = (0..300u32).map(|i| 100_000 + i * 3).collect();
        let want_u16: Vec<u32> = (0..300u32).map(|i| 100_000 + i * 40).collect();
        let want_dv: Vec<u32> = (0..167u32).map(|i| 100_000 + i * 600).collect();
        for (h, want) in [(k_bm, &want_bm), (k_u16, &want_u16), (k_dv, &want_dv)] {
            let asc: Vec<u32> = merged.cursor_hashes(&[vec![h]], 1, 2, false).collect();
            assert_eq!(&asc, want);
            let mut want_desc = want.clone();
            want_desc.reverse();
            let desc: Vec<u32> = merged.cursor_hashes(&[vec![h]], 1, 2, true).collect();
            assert_eq!(desc, want_desc);
            // Clipped sub-range [100_100..=105_000]
            let sub_want: Vec<u32> = want.iter().copied().filter(|&v| (100_100..=105_000).contains(&v)).collect();
            let sub_asc: Vec<u32> = merged.lookup_hash(h).iter_range(100_100, 105_000, false).collect();
            assert_eq!(sub_asc, sub_want);
            let mut sub_desc_want = sub_want.clone();
            sub_desc_want.reverse();
            let sub_desc: Vec<u32> = merged.lookup_hash(h).iter_range(100_100, 105_000, true).collect();
            assert_eq!(sub_desc, sub_desc_want);
        }
        // AND(k_probe, k_u16) and AND(k_probe, k_dv) in both directions!
        let want_and_u16: Vec<u32> = (0..167u32)
            .filter(|&i| i % 7 == 0 && i * 600 <= 299 * 40)
            .map(|i| 100_000 + i * 600)
            .collect();
        let got_and_asc: Vec<u32> = merged.cursor_hashes(&[vec![k_probe], vec![k_u16]], 1, 2, false).collect();
        assert_eq!(got_and_asc, want_and_u16);
        let mut want_and_desc = want_and_u16.clone();
        want_and_desc.reverse();
        let got_and_desc: Vec<u32> = merged.cursor_hashes(&[vec![k_probe], vec![k_u16]], 1, 2, true).collect();
        assert_eq!(got_and_desc, want_and_desc);

        // Generic size_band sanity check up to 16 GiB
        assert_eq!(size_band(10 << 20, DEFAULT_MAX_SEG_BYTES), 0);
        assert_eq!(size_band(32 << 20, DEFAULT_MAX_SEG_BYTES), 1);
        assert_eq!(size_band(128 << 20, DEFAULT_MAX_SEG_BYTES), 2);
        assert_eq!(size_band(512 << 20, DEFAULT_MAX_SEG_BYTES), 3);
        assert_eq!(size_band(2 << 30, DEFAULT_MAX_SEG_BYTES), 4);
        assert_eq!(size_band(8 << 30, DEFAULT_MAX_SEG_BYTES), 5);
        assert_eq!(size_band(16 << 30, DEFAULT_MAX_SEG_BYTES), u8::MAX);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn crc32c_combine_matches_concat() {
        let mut a = Vec::with_capacity(4097);
        for i in 0..4097usize {
            a.push(((i * 131 + 17) & 0xff) as u8);
        }
        for len2 in [0usize, 1, 2, 3, 7, 8, 15, 16, 127, 128, 1024, 4096, 65537] {
            let b: Vec<u8> = (0..len2).map(|i| ((i * 37 + 99) & 0xff) as u8).collect();
            let mut ab = a.clone();
            ab.extend_from_slice(&b);
            let want = crc32c(&ab);
            let got = crc32c_combine(crc32c(&a), crc32c(&b), len2 as u64);
            assert_eq!(got, want, "crc32c_combine mismatch for len2={len2}");
        }
    }

    #[test]
    fn seek_mid_u16_chunk_then_advance_asc_and_desc() {
        let dir = PathBuf::from(format!("target/test_tiered_u16_seek_adv_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ka = k_hash(501);
        let kb = k_hash(502);
        let mut pairs = Vec::new();
        // Both ka and kb are CHUNK_U16_BIT (gap 40/60 -> span ~5120..7680 <= 65535), intersecting mid-chunk!
        for i in 0..300u32 {
            pairs.push((i * 40, ka));
            pairs.push((i * 60, kb));
        }
        let blk = Arc::new(mk_tip(1, 1, 1, 20_000, &pairs));
        let seg = HistorySegment::build_from_blocks(&dir, 1, &[blk], true).unwrap();

        let want_asc: Vec<u32> = (0..18_000u32)
            .filter(|&v| v % 40 == 0 && v < 300 * 40 && v % 60 == 0 && v < 300 * 60)
            .collect();
        let mut want_desc = want_asc.clone();
        want_desc.reverse();

        // Direct seek(mid) -> advance() check in ASC and DESC
        let mut it_asc = seg.lookup_hash(ka).iter_range(0, 20_000, false);
        assert_eq!(it_asc.seek(2000), Some(2000));
        assert_eq!(it_asc.advance(), Some(2040));
        let mut it_desc = seg.lookup_hash(ka).iter_range(0, 20_000, true);
        assert_eq!(it_desc.seek(2000), Some(2000));
        assert_eq!(it_desc.advance(), Some(1960));

        // Full AND(u16, u16) intersection in ASC and DESC
        let got_asc: Vec<u32> = seg.cursor_hashes(&[vec![ka], vec![kb]], 1, 1, false).collect();
        assert_eq!(got_asc, want_asc, "AND(u16, u16) ASC mismatch");
        let got_desc: Vec<u32> = seg.cursor_hashes(&[vec![ka], vec![kb]], 1, 1, true).collect();
        assert_eq!(got_desc, want_desc, "AND(u16, u16) DESC mismatch");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_and_fuzzed_files_never_panic() {
        let dir = PathBuf::from(format!("target/test_tiered_corrupt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig::default();
        let bh0 = base_hash(0, 1);

        // Build a valid segment containing Inline1, Inline2, Flat, Bitmap, U16, and Varint chunks.
        let k_flat = k_hash(601);
        let k_u16 = k_hash(602);
        let mut pairs = Vec::new();
        for i in 0..10u32 {
            pairs.push((i * 100, k_flat));
        }
        for i in 0..200u32 {
            pairs.push((i * 40, k_u16));
        }
        let blk = Arc::new(mk_tip(1, 1, 1, 20_000, &pairs));
        let seg = HistorySegment::build_from_blocks(&dir, 1, &[blk], true).unwrap();
        let orig_dir = fs::read(&seg.dir_path).unwrap();
        let orig_arena = fs::read(&seg.arena_path).unwrap();
        let orig_fuse = fs::read(&seg.fuse_path).unwrap();
        let orig_blk = fs::read(seg.blk_path.as_ref().unwrap()).unwrap();
        drop(seg);

        // 1. Corrupt .dir headers: overflow hi_block, total_keys > u32::MAX, non-monotonic tx_cum, non-monotonic buckets
        {
            let mut bad = orig_dir.clone();
            bad[16..24].copy_from_slice(&u64::MAX.to_le_bytes()); // hi_block = u64::MAX
            fs::write(&dir.join("seg.000001.dir"), &bad).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());

            let mut bad2 = orig_dir.clone();
            bad2[32..40].copy_from_slice(&((u32::MAX as u64) + 5).to_le_bytes()); // total_keys > u32::MAX
            fs::write(&dir.join("seg.000001.dir"), &bad2).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());

            let mut bad3 = orig_dir.clone();
            let tx_cum_off = u64::from_le_bytes(bad3[40..48].try_into().unwrap()) as usize;
            bad3[tx_cum_off..tx_cum_off + 4].copy_from_slice(&99u32.to_le_bytes()); // tx_cum[0] != 0
            fs::write(&dir.join("seg.000001.dir"), &bad3).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());

            let mut bad4 = orig_dir.clone();
            let buckets_off = u64::from_le_bytes(bad4[48..56].try_into().unwrap()) as usize;
            bad4[buckets_off + 8..buckets_off + 16].copy_from_slice(&999999u64.to_le_bytes()); // bucket > total_keys
            fs::write(&dir.join("seg.000001.dir"), &bad4).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());

            // Truncated .dir
            fs::write(&dir.join("seg.000001.dir"), &orig_dir[..64]).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());
            fs::write(&dir.join("seg.000001.dir"), &orig_dir).unwrap();
        }

        // 2. Corrupt .arena: Flat cnt = 500 (> SUBBLOCK_LEN), truncated varints, scrambled ChunkHdr end_off -> must NEVER panic on query!
        {
            for &pos in &[0usize, 1, 2, 4, 8, 12, 16, 20, orig_arena.len().saturating_sub(12)] {
                let mut bad = orig_arena.clone();
                if pos + 4 <= bad.len() - 8 {
                    // Inject huge Flat cnt (500) or huge ChunkHdr end_off
                    bad[pos..pos + 4].copy_from_slice(&0x0002_01f4u32.to_le_bytes());
                }
                fs::write(&dir.join("seg.000001.arena"), &bad).unwrap();
                if let Ok(s) = HistorySegment::open(&dir, 1, true) {
                    assert!(s.verify_integrity().is_err());
                    // Querying corrupted arena MUST NOT panic (ASC or DESC, single or AND)!
                    let _a: Vec<u32> = s.cursor_hashes(&[vec![k_flat]], 1, 1, false).take(200).collect();
                    let _b: Vec<u32> = s.cursor_hashes(&[vec![k_flat]], 1, 1, true).take(200).collect();
                    let _c: Vec<u32> = s.cursor_hashes(&[vec![k_u16]], 1, 1, false).take(200).collect();
                    let _d: Vec<u32> = s.cursor_hashes(&[vec![k_u16]], 1, 1, true).take(200).collect();
                    let _e: Vec<u32> = s.cursor_hashes(&[vec![k_flat], vec![k_u16]], 1, 1, true).take(200).collect();
                }
            }
            fs::write(&dir.join("seg.000001.arena"), &orig_arena).unwrap();
        }

        // 3. Corrupt .fuse and .blk -> rejected cleanly on open
        {
            let mut bf = orig_fuse.clone();
            bf[16] ^= 0xff;
            fs::write(&dir.join("seg.000001.fuse"), &bf).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());
            fs::write(&dir.join("seg.000001.fuse"), &orig_fuse).unwrap();

            fs::write(&dir.join("seg.000001.blk"), &orig_blk[..16]).unwrap();
            assert!(HistorySegment::open(&dir, 1, true).is_err());
            fs::write(&dir.join("seg.000001.blk"), &orig_blk).unwrap();
        }

        // 4. Corrupt MANIFEST -> rejected cleanly on TieredStore::open
        {
            fs::write(dir.join("MANIFEST"), b"HMAN0002garbage").unwrap();
            assert!(TieredStore::open(&dir, 1, Some((0, bh0)), cfg).is_err());
        }

        // 5. Unsorted/duplicate postings in external LVWL0003 live log -> deduplicated cleanly on replay!
        let dir2 = PathBuf::from(format!("target/test_tiered_unsorted_wal_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir2);
        {
            let mut st = TieredStore::open(&dir2, 1, Some((0, bh0)), cfg).unwrap();
            st.append_block(mk_tip(1, 1, 1, 5, &[(2, k_flat), (0, k_flat), (2, k_flat)])).unwrap();
        }
        let st2 = TieredStore::open(&dir2, 1, Some((0, bh0)), cfg).unwrap();
        let got: Vec<(u64, u32)> = st2.live.cursor_hashes(&[vec![k_flat]], 1, 1, false).collect();
        assert_eq!(got, vec![(1, 0), (1, 2)]);

        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn concurrent_writer_open_cannot_clobber_pending_segment() {
        let dir = PathBuf::from(format!("target/test_concurrent_writer_open_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig::default();
        let bh0 = base_hash(0, 1);
        let mut st = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
        let g = st.alloc_gen();
        let seg = HistorySegment::build_from_blocks(
            &dir,
            g,
            &[Arc::new(mk_tip(1, 1, 1, 2, &[(0, k_hash(1))]))],
            true,
        )
        .unwrap();
        // Second writable open while writer holds dir MUST fail (file lock) and NEVER delete uncommitted seg!
        assert!(
            TieredStore::open(&dir, 1, Some((0, bh0)), cfg).is_err(),
            "second concurrent writable open must be rejected by lock"
        );
        assert!(
            dir.join(format!("seg.{g:06}.dir")).exists(),
            "pending uncommitted segment must not be deleted by concurrent open"
        );
        st.commit_sealed_batch(seg).unwrap();
        drop(st);
        let reopened = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(reopened.synced_hi(), Some(1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_posting_rejected_on_open_and_merge() {
        let dir = PathBuf::from(format!("target/test_damaged_posting_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let k = k_hash(42);
        let b1 = Arc::new(mk_tip(1, 1, 1, 4, &[(0, k)]));
        let b2 = Arc::new(mk_tip(2, 1, 1, 4, &[(0, k)]));
        let s1 = HistorySegment::build_from_blocks(&dir, 1, &[b1], true).unwrap();
        let s2 = HistorySegment::build_from_blocks(&dir, 2, &[b2], true).unwrap();

        // Corrupt inline posting inside seg.000001.dir (flip tx 0 -> tx 1 without updating CRC32C)
        let dir_path = dir.join("seg.000001.dir");
        let mut raw = fs::read(&dir_path).unwrap();
        let slots_off = u64::from_le_bytes(raw[56..64].try_into().unwrap()) as usize;
        let slot = u64::from_le_bytes(raw[slots_off..slots_off + 8].try_into().unwrap());
        let damaged = slot | 1; // changes inline tx 0 -> tx 1!
        raw[slots_off..slots_off + 8].copy_from_slice(&damaged.to_le_bytes());
        fs::write(&dir_path, &raw).unwrap();

        // 1. Fresh open MUST reject the damaged segment!
        assert!(
            HistorySegment::open(&dir, 1, true).is_err(),
            "HistorySegment::open must reject CRC-damaged .dir posting"
        );
        // 2. Even an already-open segment MUST fail merge_many rather than laundering corruption!
        assert!(
            HistorySegment::merge_many(&dir, 3, &[s1, s2]).is_err(),
            "merge_many must reject CRC-damaged input segment and never write a valid merged segment"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_corrupt_live_log_then_bulk_batch_reopens_cleanly() {
        let dir = PathBuf::from(format!("target/test_corrupt_live_reopen_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig::default();
        let bh0 = base_hash(0, 1);
        {
            let mut st = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
            st.append_block(mk_tip(1, 1, 1, 2, &[(0, k_hash(1))])).unwrap();
            // Corrupt first record in live.000001.log so replay yields 0 live blocks while live_gen > 0!
            let lp = live_log_path(&dir, st.live_gen);
            let mut raw = fs::read(&lp).unwrap();
            raw[WAL_HEADER_LEN + 10] ^= 0xff;
            fs::write(&lp, &raw).unwrap();
        }
        {
            let mut st = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
            assert!(st.live.is_empty());
            let g = st.alloc_gen();
            let seg = HistorySegment::build_from_blocks(
                &dir,
                g,
                &[
                    Arc::new(mk_tip(1, 1, 1, 2, &[(0, k_hash(1))])),
                    Arc::new(mk_tip(2, 1, 1, 2, &[(0, k_hash(2))])),
                ],
                true,
            )
            .unwrap();
            st.commit_sealed_batch(seg).unwrap();
        }
        // Reopen MUST succeed cleanly (MANIFEST must not reference stale live_gen with old first_block)!
        let reopened = TieredStore::open(&dir, 1, Some((0, bh0)), cfg).unwrap();
        assert_eq!(reopened.synced_hi(), Some(2));
        assert_eq!(reopened.live_gen, 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hw_crc32c_matches_sw_reference() {
        let mut buf = vec![0u8; 10_000];
        let mut x = 0x1234_5678_9abc_def0u64;
        for b in &mut buf {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            *b = (x >> 32) as u8;
        }
        for len in [0usize, 1, 7, 8, 15, 31, 64, 511, 1024, 3071, 3072, 3073, 4096, 8193, 10_000] {
            for init in [0u32, 0xdead_beef, 0xFFFF_FFFF, 0x1234_5678] {
                assert_eq!(
                    crc32c_update(init, &buf[..len]),
                    crc32c_sw(init, &buf[..len]),
                    "HW CRC32C mismatch at len={len} init={init:#x}"
                );
            }
        }
    }

    #[test]
    fn live_ram_streams_16k_blocks_in_microseconds() {
        let mut ram = LiveRam::new();
        let k = k_hash(777);
        for b in 1..=16_384u64 {
            ram.push_ram(
                Arc::new(mk_tip(b, 1, 1, 4, &[(0, k), (2, k), (1, k_hash(b))])),
                b * 128,
            );
        }
        assert!(ram.all_traced_in(1, 6));
        assert!(!ram.all_traced_in(1, 7));
        // Pulling first complete matching block (DESC with tx_desc=true) must return txs in descending order [2, 0]!
        let (w_desc, nb_desc) = ram.next_wave_blocks(&[vec![k]], 1, 16_384, true, true, 1, 16);
        assert_eq!(w_desc.len(), 1);
        assert_eq!(w_desc[0].0, 16_384);
        assert_eq!(w_desc[0].1, vec![2, 0]);
        assert_eq!(nb_desc, Some(16_383));

        let (w_asc, nb_asc) = ram.next_wave_blocks(&[vec![k]], 1, 16_384, false, true, 4, 16);
        assert_eq!(w_asc.len(), 4);
        assert_eq!(w_asc.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 2, 3, 4]);
        assert_eq!(w_asc[0].1, vec![0, 2]);
        assert_eq!(nb_asc, Some(5));
    }

    #[test]
    fn repeated_syncdir_failures_never_leak_segments() {
        let dir = PathBuf::from(format!("target/test_syncdir_no_leak_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig::default();
        let mut st = TieredStore::open(&dir, 1, Some((0, base_hash(0, 1))), cfg).unwrap();
        let k = k_hash(42);
        for b in 1..=6u64 {
            st.append_block(mk_tip(b, 1, 1, 2, &[(0, k)])).unwrap();
        }
        // First seal hits manifest.syncdir -> MANIFEST renamed, manifest_dir_dirty = true!
        let to_seal: Vec<Arc<TipBlock>> = st.live.blocks.iter().take(2).cloned().collect();
        let g1 = st.alloc_gen();
        let s1 = HistorySegment::build_from_blocks(&dir, g1, &to_seal, true).unwrap();
        set_failpoint(Some("manifest.syncdir"));
        assert!(st.commit_seal_prefix_batch(vec![s1], 2).is_err());
        assert!(st.manifest_dir_dirty);

        // Repeated commit attempts while sync_dir stays broken MUST clean up their pre-built segment files!
        for _ in 0..2 {
            let prefix: Vec<Arc<TipBlock>> = st.live.blocks.iter().take(2).cloned().collect();
            let g_leak = st.alloc_gen();
            let s_leak = HistorySegment::build_from_blocks(&dir, g_leak, &prefix, true).unwrap();
            set_failpoint(Some("manifest.syncdir"));
            assert!(st.commit_seal_prefix_batch(vec![s_leak], 2).is_err());
            assert!(
                !dir.join(format!("seg.{g_leak:06}.dir")).exists()
                    && !dir.join(format!("seg.{g_leak:06}.arena")).exists()
                    && !dir.join(format!("seg.{g_leak:06}.fuse")).exists()
                    && !dir.join(format!("seg.{g_leak:06}.blk")).exists(),
                "failed commit_seal_prefix_batch leaked seg.{g_leak:06}.* files on disk!"
            );
        }
        // Same for commit_compact and commit_sealed_batch when dirtyDir flush fails:
        let g_cmp = st.alloc_gen();
        let s_cmp = HistorySegment::build_from_blocks(
            &dir,
            g_cmp,
            &st.live.blocks.iter().take(2).cloned().collect::<Vec<_>>(),
            true,
        )
        .unwrap();
        set_failpoint(Some("manifest.syncdir"));
        assert!(st.commit_compact(0, &[g1], s_cmp).is_err());
        assert!(
            !dir.join(format!("seg.{g_cmp:06}.dir")).exists(),
            "failed commit_compact leaked seg.{g_cmp:06}.* files on disk!"
        );
        let g_bulk = st.alloc_gen();
        let s_bulk = HistorySegment::build_from_blocks(
            &dir,
            g_bulk,
            &st.live.blocks.iter().take(2).cloned().collect::<Vec<_>>(),
            true,
        )
        .unwrap();
        set_failpoint(Some("manifest.syncdir"));
        assert!(st.commit_sealed_batch(s_bulk).is_err());
        assert!(
            !dir.join(format!("seg.{g_bulk:06}.dir")).exists(),
            "failed commit_sealed_batch leaked seg.{g_bulk:06}.* files on disk!"
        );

        set_failpoint(None);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_intersection_bounds_live_scan_window() {
        let mut ram = LiveRam::new();
        let ka = k_hash(1001);
        let kb = k_hash(2002);
        let km = k_hash(9999);
        for b in 1..=16_384u64 {
            // ka on tx 0, kb on tx 1 -> dense in all 16,384 blocks, ZERO intersection!
            ram.push_ram(Arc::new(mk_tip(b, 1, 1, 2, &[(0, ka), (1, kb)])), b * 64);
        }
        // Empty 2-filter intersection MUST stop after scanning <= MAX_LIVE_SCAN_BLOCKS (not all 16,384)!
        let (w_desc, nb_desc) =
            ram.next_wave_blocks(&[vec![ka], vec![kb]], 1, 16_384, true, true, 16, 16);
        assert!(w_desc.is_empty());
        assert_eq!(
            nb_desc,
            Some(16_384 - MAX_LIVE_SCAN_BLOCKS),
            "empty DESC intersection must yield lock after MAX_LIVE_SCAN_BLOCKS"
        );
        let (w_asc, nb_asc) =
            ram.next_wave_blocks(&[vec![ka], vec![kb]], 1, 16_384, false, true, 16, 16);
        assert!(w_asc.is_empty());
        assert_eq!(
            nb_asc,
            Some(1 + MAX_LIVE_SCAN_BLOCKS),
            "empty ASC intersection must yield lock after MAX_LIVE_SCAN_BLOCKS"
        );
        // Missing key short-circuits immediately in O(1) without scanning windows!
        let (w_miss, nb_miss) =
            ram.next_wave_blocks(&[vec![ka], vec![km]], 1, 16_384, true, true, 16, 16);
        assert!(w_miss.is_empty());
        assert_eq!(nb_miss, None);
    }

    #[test]
    fn all_traced_in_handles_outside_untraced_gap_fast() {
        let mut ram = LiveRam::new();
        let k = k_hash(42);
        for b in 1..=4_096u64 {
            let mut tb = mk_tip(b, 1, 1, 1, &[(0, k)]);
            // Only block 1 is untraced; blocks 2..=4096 are all traced!
            tb.has_traces = b != 1;
            ram.push_ram(Arc::new(tb), b * 64);
        }
        assert!(!ram.all_traced_in(1, 4_096));
        assert!(!ram.all_traced_in(1, 1));
        assert!(ram.all_traced_in(2, 4_096));
        assert!(ram.all_traced_in(100, 4_000));
        // Pop block 1 -> now untraced set is empty!
        ram.pop_front_n(1, VecDeque::new());
        assert!(ram.all_traced_in(2, 4_096));
        // Push an untraced block at the tail, then roll it back!
        let mut tb_tail = mk_tip(4_097, 1, 1, 1, &[(0, k)]);
        tb_tail.has_traces = false;
        ram.push_ram(Arc::new(tb_tail), 4_097 * 64);
        assert!(!ram.all_traced_in(2, 4_097));
        assert!(ram.all_traced_in(2, 4_096));
        ram.rollback_ram(4_096);
        assert!(ram.all_traced_in(2, 4_096));
    }

    #[test]
    fn sealed_all_traced_in_matches_oracle_all_intervals() {
        let dir = PathBuf::from(format!("target/test_sealed_all_traced_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let k = k_hash(7);
        // 130 blocks crossing multiple byte & 64-bit word boundaries, with untraced holes at
        // bit 0 (same-byte prefix bug!), bit 7, bit 8, bit 63, bit 64, bit 127, bit 129.
        let untraced = [1u64, 8, 9, 64, 65, 128, 130];
        let blks: Vec<Arc<TipBlock>> = (1..=130u64)
            .map(|b| {
                let mut tb = mk_tip(b, 1, 1, 1, &[(0, k)]);
                tb.has_traces = !untraced.contains(&b);
                Arc::new(tb)
            })
            .collect();
        let seg = HistorySegment::build_from_blocks(&dir, 1, &blks, true).unwrap();
        let mut checked = 0usize;
        for lo in 1..=130u64 {
            for hi in lo..=130u64 {
                let exp = (lo..=hi).all(|b| seg.is_block_traced(b));
                let got = seg.all_traced_in(lo, hi);
                assert_eq!(
                    got, exp,
                    "HistorySegment::all_traced_in({lo}, {hi}) = {got}, expected {exp}"
                );
                checked += 1;
            }
        }
        assert_eq!(checked, 130 * 131 / 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn genesis_block_zero_lifecycle_and_flags_isolation() {
        let dir = PathBuf::from(format!("target/test_genesis_flags_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg = TieredConfig::default();
        // 1. Fresh store starting at genesis block 0 (parent_hash == [0u8; 32])
        let mut st = TieredStore::open(&dir, 0, None, cfg).unwrap();
        assert_eq!(st.synced_hi(), None);
        assert_eq!(st.next_block(), 0);
        let mut b0 = mk_tip(0, 1, 1, 1, &[(0, k_hash(100))]);
        b0.bref.parent_hash = [0u8; 32];
        st.append_block(b0).unwrap();
        for b in 1..=3u64 {
            st.append_block(mk_tip(b, 1, 1, 1, &[(0, k_hash(100 + b))])).unwrap();
        }
        assert_eq!(st.synced_hi(), Some(3));
        // Seal blocks 0..=1, reopen, verify block 0 + 1..=3
        let g = st.alloc_gen();
        let prefix: Vec<Arc<TipBlock>> = st.live.blocks.iter().take(2).cloned().collect();
        let seg = HistorySegment::build_from_blocks(&dir, g, &prefix, true).unwrap();
        assert_eq!(seg.flags, HIST_FLAG_HAS_BLK);
        assert!(st.commit_seal_prefix(seg, 2).unwrap());
        drop(st);

        let mut st2 = TieredStore::open(&dir, 0, None, cfg).unwrap();
        assert_eq!(st2.segs[0].lo_block, 0);
        assert_eq!(st2.synced_hi(), Some(3));
        // Roll back to block 1 (clears live 2..=3) then roll back to None (clears everything!)
        assert_eq!(st2.rollback_to(Some(1)).unwrap(), 2);
        assert_eq!(st2.synced_hi(), Some(1));
        assert_eq!(st2.rollback_to(None).unwrap(), 2);
        assert_eq!(st2.synced_hi(), None);
        assert_eq!(st2.next_block(), 0);
        drop(st2);

        // 2. Flags mismatch isolation: CDN segment (UNTYPED_TOPICS | NO_TX, no .blk) vs live segment (HAS_BLK)
        let dir2 = PathBuf::from(format!("target/test_flags_iso_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir2);
        let cdn = HistorySegment::build_from_sharded_stream(
            &dir2,
            1,
            0,
            1,
            HIST_FLAG_UNTYPED_TOPICS | HIST_FLAG_NO_TX,
            &[0u8; 32],
            &[0, 1, 2],
            &[0b11],
            None,
            |outer, out| {
                let h = k_hash(50);
                if (h & 0xff) as usize == outer {
                    out.push((h, 0));
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(cdn.flags, HIST_FLAG_UNTYPED_TOPICS | HIST_FLAG_NO_TX);
        assert!(cdn.block_ref(0).is_none());
        let mut live_segs = vec![cdn];
        for b in 2..=4u64 {
            let s = HistorySegment::build_from_blocks(
                &dir2,
                b,
                &[Arc::new(mk_tip(b, 1, 1, 1, &[(0, k_hash(50))]))],
                true,
            )
            .unwrap();
            live_segs.push(s);
        }
        // pick_compact_group must NOT group CDN segment 0 with live segments 1..=3!
        assert!(pick_compact_group(&live_segs, cfg).is_none());
        // merge_many MUST reject mixing different flags!
        assert!(HistorySegment::merge_many(&dir2, 99, &live_segs[0..2]).is_err());
        // Deleting .blk on a HIST_FLAG_HAS_BLK segment MUST fail open even with require_blk=false!
        fs::remove_file(dir2.join("seg.000002.blk")).unwrap();
        assert!(HistorySegment::open(&dir2, 2, false).is_err());
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn gallop_first_and_last_false_exhaustive() {
        for end in 0..=135usize {
            for start in 0..=end {
                for first_false in start..=end {
                    let got = gallop_first_false(start, end, |i| i < first_false);
                    assert_eq!(got, first_false, "gallop_first_false start={start} end={end} target={first_false}");
                }
                for last_false_p1 in start..=end {
                    let got = gallop_last_false(start, end, |i| i >= last_false_p1);
                    let want = if last_false_p1 > start { Some(last_false_p1 - 1) } else { None };
                    assert_eq!(got, want, "gallop_last_false start={start} end={end} target={last_false_p1}");
                }
            }
        }
    }
}
