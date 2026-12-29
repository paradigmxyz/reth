//! Single-commit `HMAN0002` + `HIST0003` + `LVWL0003` + `MIPB0001` client index engine.
//!
//! Directly shares the exact binary format, 3-way chunk codec, zero-decode seek,
//! `mincore` + `MADV_WILLNEED` prefetch, zero-copy streaming merge, and zero-truncate
//! WAL rotation state machine (`TieredIndex.tla`) with standalone `mip16d`.

#![allow(dead_code, missing_docs, missing_debug_implementations)]

pub mod fuse;
pub mod hash;
pub mod mmap;
pub mod tiered;

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, RwLock};

pub use self::hash::{
    DEFAULT_SEED, H42_MASK, TAG_ETH_IN, TAG_ETH_OUT, TAG_INT_ETH_IN, TAG_INT_ETH_OUT,
    TAG_LOG_ADDR, TAG_LOG_ADDR_T0, TAG_LOG_T0, TAG_LOG_T0_T1, TAG_LOG_T0_T2, TAG_LOG_T1,
    TAG_LOG_T2, TAG_LOG_T3, TAG_LOG_TOPIC_ANY, TAG_TRACE_FROM, TAG_TRACE_TO, TAG_TRACE_TO_SEL,
    TAG_TX_ETH_IN, TAG_TX_ETH_OUT, TAG_TX_FROM, TAG_TX_TO, TAG_TX_TO_SEL, hash_tag_addr,
    hash_tag_addr_sel, hash_tag_addr_t0, hash_tag_t0_ti, hash_tag_topic, hash_tag_topic_any,
    hash42, wyhash64,
};
pub use self::tiered::{
    DEFAULT_COMPACT_FANIN, DEFAULT_MAX_SEG_BYTES, DEFAULT_MAX_SEG_TXS, HIST_FLAG_HAS_BLK,
    HIST_FLAG_NO_TX, HIST_FLAG_UNTYPED_TOPICS, HistorySegment, LiveClauseCursor, MAX_BLOCK_TXS,
    Manifest, TieredConfig, TieredStore, live_log_path, pick_compact_group, sync_dir,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockRef {
    pub number: u64,
    pub hash: [u8; 32],
    pub parent_hash: [u8; 32],
    pub miner: [u8; 20],
    pub timestamp: u64,
}

#[derive(Clone, Debug)]
pub struct TipBlock {
    pub bref: BlockRef,
    pub tx_count: u32,
    pub has_traces: bool,
    /// Sorted, deduplicated `(tx_index << 42) | h42` postings.
    pub postings: Vec<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct BlockTx {
    pub block_num: u64,
    pub tx_index: u32,
}

#[derive(Clone, Debug)]
pub struct BlockEvent {
    pub block_num: u64,
    pub block_hash: [u8; 32],
    pub parent_hash: [u8; 32],
    pub miner: [u8; 20],
    pub timestamp: u64,
    pub traced: bool,
    pub tx_count: u32,
    pub postings: Vec<(u64, u32)>,
}

#[derive(Clone, Copy, Debug)]
pub struct EngineConfig {
    pub seal_blocks: usize,
    pub unfinalized_window: usize,
    pub max_seg_bytes: u64,
    pub max_seg_txs: u64,
    pub compact_fanin: usize,
    pub write_blk: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            seal_blocks: 128,
            unfinalized_window: 64,
            max_seg_bytes: DEFAULT_MAX_SEG_BYTES,
            max_seg_txs: DEFAULT_MAX_SEG_TXS,
            compact_fanin: DEFAULT_COMPACT_FANIN,
            write_blk: true,
        }
    }
}

impl EngineConfig {
    pub fn tiered(&self) -> TieredConfig {
        TieredConfig {
            max_seg_bytes: self.max_seg_bytes,
            max_seg_txs: self.max_seg_txs,
            compact_fanin: self.compact_fanin.max(2),
        }
    }
}

fn detect_existing_start(dir: &Path, default_start: u64) -> io::Result<u64> {
    let Some(m) = Manifest::load(dir)? else {
        return Ok(default_start);
    };
    if let Some(&first_seg) = m.seg_gens.first() {
        return Ok(HistorySegment::open_unverified(dir, first_seg)?.lo_block);
    }
    if m.live_gen > 0 {
        let raw = fs::read(live_log_path(dir, m.live_gen))?;
        if raw.len() >= 16 && &raw[0..8] == b"LVWL0003" {
            return Ok(u64::from_le_bytes(raw[8..16].try_into().unwrap()));
        }
    }
    Ok(default_start)
}

pub struct Engine {
    cfg: EngineConfig,
    store: RwLock<TieredStore>,
}

/// Best-effort inspection only. Opening a store must distinguish a missing pin from a damaged one.
pub fn read_anchor(dir: &Path) -> Option<(u64, [u8; 32])> {
    load_anchor(dir).ok().flatten()
}

fn load_anchor(dir: &Path) -> io::Result<Option<(u64, [u8; 32])>> {
    let body = match fs::read_to_string(dir.join("anchor.json")) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid anchor.json");
    let (height, digest) = body
        .trim()
        .strip_prefix(r#"{"block":"#)
        .and_then(|v| v.strip_suffix(r#""}"#))
        .and_then(|v| v.split_once(r#","hash":"0x"#))
        .ok_or_else(invalid)?;
    if !height.bytes().all(|b| b.is_ascii_digit())
        || (height.len() > 1 && height.starts_with('0'))
        || digest.len() != 64
    {
        return Err(invalid());
    }
    let block = height.parse().map_err(|_| invalid())?;
    let mut hash = [0u8; 32];
    for (out, pair) in hash.iter_mut().zip(digest.as_bytes().chunks_exact(2)) {
        let hi = hex_nibble(pair[0]).ok_or_else(invalid)?;
        let lo = hex_nibble(pair[1]).ok_or_else(invalid)?;
        *out = (hi << 4) | lo;
    }
    Ok(Some((block, hash)))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub fn save_anchor(dir: &Path, block: u64, hash: [u8; 32]) -> io::Result<()> {
    let tmp = dir.join("anchor.json.tmp");
    let dst = dir.join("anchor.json");
    let mut h = String::with_capacity(66);
    h.push_str("0x");
    for b in hash {
        use std::fmt::Write as _;
        let _ = write!(h, "{b:02x}");
    }
    let body = format!("{{\"block\":{block},\"hash\":\"{h}\"}}");
    {
        let mut f = File::create(&tmp)?;
        f.write_all(body.as_bytes())?;
        f.sync_all()?;
    }
    fs::rename(&tmp, &dst)?;
    sync_dir(dir)?;
    Ok(())
}

fn clear_anchor(dir: &Path) {
    for name in ["anchor.json", "anchor.json.tmp", "base_anchor.json", "base_anchor.json.tmp"] {
        let _ = fs::remove_file(dir.join(name));
    }
}

pub fn build_tx_clauses(
    flags: u32,
    all_traced: bool,
    froms: Option<&[[u8; 20]]>,
    tos: Option<&[[u8; 20]]>,
    sels: Option<&[[u8; 4]]>,
) -> Option<Vec<Vec<u64>>> {
    let mut clauses = Vec::new();
    if (flags & HIST_FLAG_NO_TX) != 0 {
        if !all_traced {
            return None;
        }
        if let Some(fs) = froms {
            clauses.push(fs.iter().map(|a| hash_tag_addr(TAG_TRACE_FROM, a)).collect());
        }
        if let Some(ts) = tos {
            clauses.push(ts.iter().map(|a| hash_tag_addr(TAG_TRACE_TO, a)).collect());
        }
    } else {
        if let Some(fs) = froms {
            clauses.push(fs.iter().map(|a| hash_tag_addr(TAG_TX_FROM, a)).collect());
        }
        if let (Some(ts), Some(ss)) = (tos, sels)
            && ts.len() * ss.len() <= 32
        {
            let mut cl = Vec::with_capacity(ts.len() * ss.len());
            for a in ts {
                for s in ss {
                    cl.push(hash_tag_addr_sel(TAG_TX_TO_SEL, a, s));
                }
            }
            clauses.push(cl);
        } else if let Some(ts) = tos {
            clauses.push(ts.iter().map(|a| hash_tag_addr(TAG_TX_TO, a)).collect());
        }
    }
    (!clauses.is_empty()).then_some(clauses)
}

pub fn build_log_clauses(
    flags: u32,
    addrs: Option<&[[u8; 20]]>,
    topics: &[Option<Vec<[u8; 32]>>],
) -> Option<Vec<Vec<u64>>> {
    let mut clauses = Vec::new();
    if (flags & HIST_FLAG_UNTYPED_TOPICS) != 0 {
        if let Some(as_) = addrs {
            clauses.push(as_.iter().map(|a| hash_tag_addr(TAG_LOG_ADDR, a)).collect());
        }
        for entry in topics {
            if let Some(ts) = entry {
                clauses.push(ts.iter().map(hash_tag_topic_any).collect());
            }
        }
        return (!clauses.is_empty()).then_some(clauses);
    }
    let t0_opt = topics.first().and_then(Option::as_deref);
    if let (Some(as_), Some(t0s)) = (addrs, t0_opt)
        && as_.len() * t0s.len() <= 32
    {
        let mut cl = Vec::with_capacity(as_.len() * t0s.len());
        for a in as_ {
            for t0 in t0s {
                cl.push(hash_tag_addr_t0(a, t0));
            }
        }
        clauses.push(cl);
    } else {
        if let Some(as_) = addrs {
            clauses.push(as_.iter().map(|a| hash_tag_addr(TAG_LOG_ADDR, a)).collect());
        }
        if let Some(t0s) = t0_opt {
            clauses.push(t0s.iter().map(|t| hash_tag_topic(0, t)).collect());
        }
    }
    for (pos, entry) in topics.iter().enumerate().skip(1) {
        let Some(ts) = entry.as_deref() else { continue };
        if let Some(t0s) = t0_opt
            && (pos == 1 || pos == 2)
            && t0s.len() * ts.len() <= 32
        {
            let tag = if pos == 1 { TAG_LOG_T0_T1 } else { TAG_LOG_T0_T2 };
            let mut cl = Vec::with_capacity(t0s.len() * ts.len());
            for t0 in t0s {
                for ti in ts {
                    cl.push(hash_tag_t0_ti(tag, t0, ti));
                }
            }
            clauses.push(cl);
        } else {
            clauses.push(ts.iter().map(|t| hash_tag_topic(pos, t)).collect());
        }
    }
    (!clauses.is_empty()).then_some(clauses)
}

pub fn build_frame_clauses(
    _flags: u32,
    _transfers_only: bool,
    froms: Option<&[[u8; 20]]>,
    tos: Option<&[[u8; 20]]>,
    _sels: Option<&[[u8; 4]]>,
) -> Option<Vec<Vec<u64>>> {
    let mut clauses = Vec::new();
    if let Some(fs) = froms {
        clauses.push(fs.iter().map(|a| hash_tag_addr(TAG_TRACE_FROM, a)).collect());
    }
    if let Some(ts) = tos {
        clauses.push(ts.iter().map(|a| hash_tag_addr(TAG_TRACE_TO, a)).collect());
    }
    (!clauses.is_empty()).then_some(clauses)
}

fn hashless_boundary(s: &TieredStore) -> Option<u64> {
    s.segs.iter().rev().find(|seg| seg.hi_hash == [0u8; 32]).map(|seg| seg.hi_block)
}

fn hashless_anchor_hash(s: &TieredStore, boundary: u64) -> Option<[u8; 32]> {
    let next_blk = boundary + 1;
    if let Some(b) = s.live.get_block(next_blk) {
        return Some(b.bref.parent_hash);
    }
    let idx = s.segs.partition_point(|seg| seg.hi_block < next_blk);
    if let Some(seg) = s.segs.get(idx)
        && seg.lo_block <= next_blk
        && let Some(r) = seg.block_ref(next_blk)
    {
        return Some(r.parent_hash);
    }
    s.anchor.filter(|(b, _)| *b == boundary).map(|(_, h)| h)
}

impl Engine {
    pub fn open(dir: &Path, start_block: u64, cfg: EngineConfig) -> io::Result<(Self, bool)> {
        let actual_start = detect_existing_start(dir, start_block)?;
        let st = TieredStore::open(dir, actual_start, None, cfg.tiered())?;
        let recovered = st.live_tail_torn;
        Ok((Self { cfg, store: RwLock::new(st) }, recovered))
    }

    pub fn open_readonly(dir: &Path, cfg: EngineConfig) -> io::Result<Self> {
        let actual_start = detect_existing_start(dir, 0)?;
        let st = TieredStore::open_readonly(dir, actual_start, None, cfg.tiered())?;
        Ok(Self { cfg, store: RwLock::new(st) })
    }

    pub fn mark_clean(&self) -> io::Result<()> {
        Ok(())
    }

    pub fn indexed_range(&self) -> Option<(u64, u64)> {
        let s = self.store.read().unwrap();
        let hi = s.synced_hi()?;
        Some((s.start_block, hi))
    }

    pub fn set_start_block_if_empty(&self, start: u64) {
        let mut s = self.store.write().unwrap();
        if s.segs.is_empty() && s.live.is_empty() && start > s.start_block {
            s.start_block = start;
        }
    }

    pub fn live_base_block(&self) -> u64 {
        self.store.read().unwrap().seg_next_lo()
    }

    pub fn segment_count(&self) -> usize {
        self.store.read().unwrap().segs.len()
    }

    pub fn verify_integrity(&self) -> io::Result<()> {
        let s = self.store.read().unwrap();
        if let Some(m) = Manifest::load(&s.dir)? {
            if m.live_gen != s.live_gen || m.seg_gens.len() != s.segs.len() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "MANIFEST diverged from open Engine state",
                ));
            }
        }
        for seg in &s.segs {
            seg.verify_integrity()?;
        }
        if s.live_gen > 0 {
            let p = live_log_path(&s.dir, s.live_gen);
            let raw = fs::read(&p)?;
            if raw.len() < 16 || &raw[0..8] != b"LVWL0003" {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "corrupt LVWL0003 header"));
            }
        }
        Ok(())
    }

    pub fn push_block(&self, ev: BlockEvent) -> io::Result<()> {
        if ev.tx_count > MAX_BLOCK_TXS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("block {} tx_count {} exceeds 22-bit limit", ev.block_num, ev.tx_count),
            ));
        }
        let mut postings = Vec::with_capacity(ev.postings.len());
        for (h42, tx_idx) in ev.postings {
            if tx_idx >= ev.tx_count {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("block {} posting tx_idx {tx_idx} >= tx_count {}", ev.block_num, ev.tx_count),
                ));
            }
            postings.push(((tx_idx as u64) << 42) | (h42 & H42_MASK));
        }
        postings.sort_unstable();
        postings.dedup();
        let tb = TipBlock {
            bref: BlockRef {
                number: ev.block_num,
                hash: ev.block_hash,
                parent_hash: ev.parent_hash,
                miner: ev.miner,
                timestamp: ev.timestamp,
            },
            tx_count: ev.tx_count,
            has_traces: ev.traced,
            postings,
        };
        let mut s = self.store.write().unwrap();
        s.append_block(tb).map_err(io::Error::other)?;
        let threshold = self.cfg.seal_blocks.saturating_add(self.cfg.unfinalized_window);
        if self.cfg.seal_blocks > 0 && s.live.len() >= threshold {
            let n = s.live.len() - self.cfg.unfinalized_window;
            self.seal_prefix_locked(&mut s, n)?;
            self.compact_locked(&mut s)?;
        }
        Ok(())
    }

    pub fn flush_sealed(&self) -> io::Result<()> {
        let mut s = self.store.write().unwrap();
        let n = s.live.len();
        if n > 0 {
            self.seal_prefix_locked(&mut s, n)?;
        }
        self.compact_locked(&mut s)
    }

    pub fn rollback_to(&self, keep_block: u64) -> io::Result<()> {
        let mut s = self.store.write().unwrap();
        let target = (keep_block >= s.start_block).then_some(keep_block);
        s.rollback_to(target)?;
        if s.anchor.is_some_and(|(ab, _)| hashless_boundary(&s) != Some(ab)) {
            s.anchor = None;
            clear_anchor(&s.dir);
        }
        Ok(())
    }

    pub fn reconcile<F>(&self, head_num: u64, mut get_hash: F) -> io::Result<u64>
    where
        F: FnMut(u64) -> Option<[u8; 32]>,
    {
        let mut s = self.store.write().unwrap();
        s.flush_dirty_dir()?;
        let Some(hi) = s.synced_hi() else {
            return Ok(s.start_block);
        };
        let hb = hashless_boundary(&s);
        // A syncing node cannot establish a fork below the imported snapshot yet.
        if hb.is_some_and(|b| head_num < b) {
            return Ok(s.next_block());
        }
        if head_num < s.start_block {
            s.rollback_to(None)?;
            s.anchor = None;
            clear_anchor(&s.dir);
            return Ok(s.start_block);
        }
        let check_hi = hi.min(head_num);
        let heal_anchor = |s: &mut TieredStore| -> io::Result<()> {
            if let Some(b) = hb
                && let Some(ah) = hashless_anchor_hash(s, b)
                && s.anchor != Some((b, ah))
            {
                save_anchor(&s.dir, b, ah)?;
                s.anchor = Some((b, ah));
            }
            Ok(())
        };
        if let Some(live_lo) = s.live.lo_block() {
            if check_hi >= live_lo {
                let mut b = check_hi;
                while b >= live_lo {
                    let stored = s.live.get_block(b).unwrap().bref.hash;
                    let Some(canon) = get_hash(b) else {
                        return Err(io::Error::other(format!("canonical hash unavailable at block {b}")));
                    };
                    if canon == stored {
                        if b < hi {
                            s.rollback_to(Some(b))?;
                        }
                        heal_anchor(&mut s)?;
                        return Ok(b + 1);
                    }
                    if b == live_lo {
                        break;
                    }
                    b -= 1;
                }
            }
        }
        for seg_idx in (0..s.segs.len()).rev() {
            let seg = &s.segs[seg_idx];
            if seg.lo_block > check_hi {
                continue;
            }
            let top = check_hi.min(seg.hi_block);
            if seg.hi_hash == [0u8; 32] {
                if hb == Some(seg.hi_block) && check_hi >= seg.hi_block {
                    let b = seg.hi_block;
                    let Some(canon) = get_hash(b) else {
                        return Err(io::Error::other(format!("canonical hash unavailable at block {b}")));
                    };
                    match hashless_anchor_hash(&s, b) {
                        Some(exp) if canon == exp => {
                            if s.anchor != Some((b, exp)) {
                                save_anchor(&s.dir, b, exp)?;
                                s.anchor = Some((b, exp));
                            }
                            if b < hi {
                                s.rollback_to(Some(b))?;
                            }
                            return Ok(b + 1);
                        }
                        Some(_) => {}
                        None => {
                            save_anchor(&s.dir, b, canon)?;
                            s.anchor = Some((b, canon));
                            return Ok(b + 1);
                        }
                    }
                }
                break;
            }
            if top == seg.hi_block {
                let Some(canon) = get_hash(top) else {
                    return Err(io::Error::other(format!("canonical hash unavailable at block {top}")));
                };
                if canon == seg.hi_hash {
                    if top < hi {
                        s.rollback_to(Some(top))?;
                    }
                    heal_anchor(&mut s)?;
                    return Ok(top + 1);
                }
            } else if let Some(bref) = seg.block_ref(top) {
                let Some(canon) = get_hash(top) else {
                    return Err(io::Error::other(format!("canonical hash unavailable at block {top}")));
                };
                if canon == bref.hash {
                    // Canonical fork happened strictly inside this immutable segment or above `top`.
                    let keep = seg.lo_block.checked_sub(1).filter(|&k| k >= s.start_block);
                    s.rollback_to(keep)?;
                    heal_anchor(&mut s)?;
                    return Ok(s.next_block());
                }
            }
        }
        s.rollback_to(None)?;
        s.anchor = None;
        clear_anchor(&s.dir);
        Ok(s.start_block)
    }

    pub fn covers_range<F>(&self, lo: u64, hi: u64, need_traces: bool, get_hash: F) -> bool
    where
        F: FnMut(u64) -> Option<[u8; 32]>,
    {
        let s = self.store.read().unwrap();
        covers_range_locked(&s, lo, hi, need_traces, get_hash)
    }

    pub fn query_candidates_checked<F>(
        &self,
        clauses: &[Vec<u64>],
        lo: u64,
        hi: u64,
        desc: bool,
        need_traces: bool,
        get_hash: F,
    ) -> Option<Vec<BlockTx>>
    where
        F: FnMut(u64) -> Option<[u8; 32]>,
    {
        self.query_candidates_batch_checked(clauses, lo, hi, desc, need_traces, 0, get_hash)
            .map(|(cands, _, _)| cands)
    }

    pub fn query_candidates_batch_checked<F>(
        &self,
        clauses: &[Vec<u64>],
        lo: u64,
        hi: u64,
        desc: bool,
        need_traces: bool,
        max_blocks: usize,
        get_hash: F,
    ) -> Option<(Vec<BlockTx>, u64, bool)>
    where
        F: FnMut(u64) -> Option<[u8; 32]>,
    {
        if clauses.is_empty() {
            return None;
        }
        self.query_candidates_batch_plan_checked(
            |_flags, _all_traced| Some(clauses.to_vec()),
            lo,
            hi,
            desc,
            need_traces,
            max_blocks,
            get_hash,
        )
    }

    pub fn query_candidates_batch_plan_checked<P, F>(
        &self,
        mut plan: P,
        lo: u64,
        hi: u64,
        desc: bool,
        need_traces: bool,
        max_blocks: usize,
        get_hash: F,
    ) -> Option<(Vec<BlockTx>, u64, bool)>
    where
        P: FnMut(u32, bool) -> Option<Vec<Vec<u64>>>,
        F: FnMut(u64) -> Option<[u8; 32]>,
    {
        let s = self.store.read().unwrap();
        if !covers_range_locked(&s, lo, hi, need_traces, get_hash) {
            return None;
        }
        query_candidates_batch_plan_locked(&s, &mut plan, lo, hi, desc, max_blocks)
    }

    pub fn query_candidates(&self, clauses: &[Vec<u64>], lo: u64, hi: u64, desc: bool) -> Vec<BlockTx> {
        let s = self.store.read().unwrap();
        query_candidates_batch_plan_locked(&s, &mut |_, _| Some(clauses.to_vec()), lo, hi, desc, 0)
            .map(|(c, _, _)| c)
            .unwrap_or_default()
    }

    fn seal_prefix_locked(&self, s: &mut TieredStore, total_n: usize) -> io::Result<()> {
        let mut built = Vec::new();
        let mut pos = 0usize;
        while pos < total_n {
            let mut end = pos;
            let mut tx_sum = 0u64;
            while end < total_n {
                let tc = s.live.blocks[end].tx_count as u64;
                if end > pos && tx_sum + tc > self.cfg.max_seg_txs {
                    break;
                }
                tx_sum += tc;
                end += 1;
            }
            let slice: Vec<Arc<TipBlock>> = s.live.blocks.range(pos..end).cloned().collect();
            let seg_id = s.alloc_gen();
            match HistorySegment::build_from_blocks(&s.dir, seg_id, &slice, self.cfg.write_blk) {
                Ok(seg) => built.push(seg),
                Err(e) => {
                    for seg in &built {
                        HistorySegment::remove_files(&s.dir, seg.id);
                    }
                    return Err(e);
                }
            }
            pos = end;
        }
        s.commit_seal_prefix_batch(built, total_n)?;
        Ok(())
    }

    fn compact_locked(&self, s: &mut TieredStore) -> io::Result<()> {
        while let Some((idx, group)) = pick_compact_group(&s.segs, s.cfg) {
            let old_gens: Vec<u64> = group.iter().map(|g| g.id).collect();
            let merged_id = s.alloc_gen();
            let merged = HistorySegment::merge_many(&s.dir, merged_id, &group)?;
            if !s.commit_compact(idx, &old_gens, merged)? {
                break;
            }
        }
        Ok(())
    }
}

fn stored_hash_at(s: &TieredStore, blk: u64) -> Option<[u8; 32]> {
    if let Some(b) = s.live.get_block(blk) {
        return Some(b.bref.hash);
    }
    let idx = s.segs.partition_point(|seg| seg.hi_block < blk);
    let seg = s.segs.get(idx)?;
    if blk < seg.lo_block {
        return None;
    }
    if blk == seg.hi_block && seg.hi_hash != [0u8; 32] {
        return Some(seg.hi_hash);
    }
    seg.block_ref(blk).map(|r| r.hash)
}

fn covers_range_locked<F>(
    s: &TieredStore,
    mut lo: u64,
    hi: u64,
    need_traces: bool,
    mut get_hash: F,
) -> bool
where
    F: FnMut(u64) -> Option<[u8; 32]>,
{
    if lo > hi {
        return true;
    }
    if lo == 0 {
        if get_hash(0).is_none() {
            return false;
        }
        if hi == 0 {
            return true;
        }
        if s.start_block == 1 {
            lo = 1;
        }
    }
    let Some(idx_hi) = s.synced_hi() else {
        return false;
    };
    if lo < s.start_block || hi > idx_hi {
        return false;
    }
    let hb = hashless_boundary(s);
    if let Some(b) = hb {
        let Some(ah) = hashless_anchor_hash(s, b) else {
            return false;
        };
        if get_hash(b) != Some(ah) {
            return false;
        }
    }
    let mut check_block = |b: u64| -> bool {
        if hb.is_some_and(|hb_blk| b <= hb_blk) {
            return true;
        }
        let Some(stored) = stored_hash_at(s, b) else {
            return false;
        };
        get_hash(b) == Some(stored)
    };
    if !check_block(idx_hi) {
        return false;
    }
    if hi != idx_hi && !check_block(hi) {
        return false;
    }
    if lo != hi && lo != idx_hi && !check_block(lo) {
        return false;
    }
    let first_seg = s.segs.partition_point(|seg| seg.hi_block < lo);
    for seg in &s.segs[first_seg..] {
        if seg.lo_block > hi {
            break;
        }
        if need_traces && !seg.all_traced_in(lo, hi) {
            return false;
        }
        if seg.hi_block != idx_hi && seg.hi_block != hi && seg.hi_block != lo {
            if !check_block(seg.hi_block) {
                return false;
            }
        }
    }
    if need_traces {
        if let (Some(live_lo), Some(live_hi)) = (s.live.lo_block(), s.live.hi_block()) {
            let a = lo.max(live_lo);
            let b = hi.min(live_hi);
            if a <= b && !s.live.all_traced_in(a, b) {
                return false;
            }
        }
    }
    true
}

struct BlockBatchState {
    out: Vec<BlockTx>,
    max_blocks: usize,
    seen_blocks: usize,
    last_block: Option<u64>,
    stopped: bool,
}

impl BlockBatchState {
    fn new(max_blocks: usize) -> Self {
        Self {
            out: Vec::new(),
            max_blocks,
            seen_blocks: 0,
            last_block: None,
            stopped: false,
        }
    }

    #[inline]
    fn push(&mut self, bt: BlockTx) -> bool {
        match self.last_block {
            Some(lb) if lb == bt.block_num => {}
            _ => {
                if self.max_blocks > 0 && self.seen_blocks >= self.max_blocks {
                    self.stopped = true;
                    return false;
                }
                self.last_block = Some(bt.block_num);
                self.seen_blocks += 1;
            }
        }
        self.out.push(bt);
        true
    }
}

fn query_candidates_batch_plan_locked<P>(
    s: &TieredStore,
    plan: &mut P,
    mut lo: u64,
    hi: u64,
    desc: bool,
    max_blocks: usize,
) -> Option<(Vec<BlockTx>, u64, bool)>
where
    P: FnMut(u32, bool) -> Option<Vec<Vec<u64>>>,
{
    if lo == 0 && s.start_block == 1 {
        lo = 1;
    }
    if lo > hi {
        return plan(0, true).map(|_| (Vec::new(), 0, false));
    }
    let first_seg = s.segs.partition_point(|seg| seg.hi_block < lo);
    let mut seg_plans: Vec<(&HistorySegment, Vec<Vec<u64>>)> = Vec::new();
    for seg in &s.segs[first_seg..] {
        if seg.lo_block > hi {
            break;
        }
        let clauses = plan(seg.flags, seg.all_traced_in(lo, hi))?;
        if clauses.is_empty() {
            return None;
        }
        seg_plans.push((seg, clauses));
    }
    let mut live_plan: Option<(u64, u64, Vec<Vec<u64>>)> = None;
    if let (Some(live_lo), Some(live_hi)) = (s.live.lo_block(), s.live.hi_block()) {
        let a = lo.max(live_lo);
        let b = hi.min(live_hi);
        if a <= b {
            let clauses = plan(0, s.live.all_traced_in(a, b))?;
            if clauses.is_empty() {
                return None;
            }
            live_plan = Some((a, b, clauses));
        }
    }
    if seg_plans.is_empty() && live_plan.is_none() {
        return plan(0, true).map(|_| (Vec::new(), 0, false));
    }
    let mut batch = BlockBatchState::new(max_blocks);
    let emit_live = |batch: &mut BlockBatchState| {
        if batch.stopped {
            return;
        }
        if let Some((a, b, ref clauses)) = live_plan {
            for (block_num, tx_index) in LiveClauseCursor::new(&s.live.inv, clauses, a, b, desc) {
                if !batch.push(BlockTx { block_num, tx_index }) {
                    return;
                }
            }
        }
    };
    let emit_seg = |seg: &HistorySegment, clauses: &[Vec<u64>], batch: &mut BlockBatchState| {
        if batch.stopped {
            return;
        }
        let mut mapper = seg.tx_block_mapper(desc);
        for local_tx in seg.cursor_hashes(clauses, lo, hi, desc) {
            if let Some((block_num, tx_index)) = mapper.map(local_tx) {
                if !batch.push(BlockTx { block_num, tx_index }) {
                    return;
                }
            }
        }
    };
    if desc {
        emit_live(&mut batch);
        for (seg, clauses) in seg_plans.iter().rev() {
            if batch.stopped {
                break;
            }
            emit_seg(seg, clauses, &mut batch);
        }
    } else {
        for (seg, clauses) in &seg_plans {
            if batch.stopped {
                break;
            }
            emit_seg(seg, clauses, &mut batch);
        }
        emit_live(&mut batch);
    }
    Some((batch.out, batch.last_block.unwrap_or(0), batch.stopped))
}

#[cfg(test)]
mod engine_tests {
    use super::*;
    use std::collections::HashMap;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let p = std::env::current_dir()
            .unwrap()
            .join(format!("target/mip16_idx_test_{tag}_{}_{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn mk_hash(b: u64, branch: u8) -> [u8; 32] {
        let mut h = [0u8; 32];
        h[0] = branch;
        h[1..9].copy_from_slice(&b.to_le_bytes());
        h[31] = 0xaa;
        h
    }

    fn mk_ev(
        b: u64,
        branch: u8,
        parent: [u8; 32],
        traced: bool,
        tx_count: u32,
        postings: Vec<(u64, u32)>,
    ) -> BlockEvent {
        BlockEvent {
            block_num: b,
            block_hash: mk_hash(b, branch),
            parent_hash: parent,
            miner: [0x11; 20],
            timestamp: 1_700_000_000 + b * 12,
            traced,
            tx_count,
            postings,
        }
    }

    #[test]
    fn engine_seal_compact_query_reorg_and_interop() {
        let dir = tmp_dir("seal_compact_reorg");
        let cfg = EngineConfig {
            seal_blocks: 32,
            unfinalized_window: 8,
            compact_fanin: 4,
            ..EngineConfig::default()
        };
        let (eng, recovered) = Engine::open(&dir, 1, cfg).unwrap();
        assert!(!recovered);

        let k_big = hash_tag_addr(TAG_LOG_ADDR, &[0xaa; 20]);
        let k_med = hash_tag_addr(TAG_TX_FROM, &[0xbb; 20]);
        let k_small = hash_tag_addr(TAG_TX_TO, &[0xcc; 20]);
        let mut hashes = HashMap::<u64, [u8; 32]>::new();
        let mut prev = [0u8; 32];
        let mut expected_and = Vec::<BlockTx>::new();

        for b in 1..=200u64 {
            let mut posts = Vec::new();
            for ti in 0..4u32 {
                posts.push((k_big, ti));
                if (b + ti as u64) % 3 == 0 {
                    posts.push((k_med, ti));
                }
                if b % 10 == 0 && ti == 2 {
                    posts.push((k_small, ti));
                    if (b + ti as u64) % 3 == 0 {
                        expected_and.push(BlockTx { block_num: b, tx_index: ti });
                    }
                }
            }
            let ev = mk_ev(b, 1, prev, b != 150, 4, posts);
            prev = ev.block_hash;
            hashes.insert(b, ev.block_hash);
            eng.push_block(ev).unwrap();
        }
        assert_eq!(eng.indexed_range(), Some((1, 200)));
        // 4-way compaction should have collapsed sealed segments.
        assert!(eng.segment_count() <= 3, "got {} segs", eng.segment_count());
        eng.verify_integrity().unwrap();

        // Exclusive lock rejects a second writable open while open_readonly succeeds.
        assert!(Engine::open(&dir, 1, cfg).is_err());
        let ro = Engine::open_readonly(&dir, cfg).unwrap();
        assert_eq!(ro.indexed_range(), Some((1, 200)));

        // Trace coverage catches block 150 gap accurately.
        assert!(!eng.covers_range(1, 200, true, |n| hashes.get(&n).copied()));
        assert!(eng.covers_range(1, 149, true, |n| hashes.get(&n).copied()));
        assert!(eng.covers_range(151, 200, true, |n| hashes.get(&n).copied()));

        // Leapfrog AND query matches expected in ASC and DESC.
        let clauses = vec![vec![k_big], vec![k_med], vec![k_small]];
        let asc = eng.query_candidates_checked(&clauses, 1, 200, false, false, |n| hashes.get(&n).copied()).unwrap();
        assert_eq!(asc, expected_and);
        let mut desc_want = expected_and.clone();
        desc_want.reverse();
        let desc = ro.query_candidates(&clauses, 1, 200, true);
        assert_eq!(desc, desc_want);

        // Unavailable hash during reconcile must NOT delete index.
        assert!(eng.reconcile(200, |_| None).is_err());
        assert_eq!(eng.indexed_range(), Some((1, 200)));

        // Shallow reorg at block 197 (shorter fork -> head 198).
        hashes.insert(197, mk_hash(197, 2));
        hashes.insert(198, mk_hash(198, 2));
        hashes.remove(&199);
        hashes.remove(&200);
        let next = eng.reconcile(198, |n| hashes.get(&n).copied()).unwrap();
        assert_eq!(next, 197);
        assert_eq!(eng.indexed_range(), Some((1, 196)));
        eng.push_block(mk_ev(197, 2, hashes[&196], true, 2, vec![(k_small, 1)])).unwrap();
        eng.push_block(mk_ev(198, 2, hashes[&197], true, 2, vec![(k_small, 0)])).unwrap();
        assert_eq!(eng.indexed_range(), Some((1, 198)));
        drop(ro);
        drop(eng);

        // Clean restart preserves full range & post-reorg state.
        let (eng2, recovered2) = Engine::open(&dir, 1, cfg).unwrap();
        assert!(!recovered2);
        assert_eq!(eng2.indexed_range(), Some((1, 198)));
        eng2.verify_integrity().unwrap();
        let got = eng2.query_candidates_checked(&[vec![k_small]], 197, 198, false, true, |n| hashes.get(&n).copied()).unwrap();
        assert_eq!(got, vec![BlockTx { block_num: 197, tx_index: 1 }, BlockTx { block_num: 198, tx_index: 0 }]);
        drop(eng2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn genesis_coverage_and_batch_streaming() {
        let dir = tmp_dir("gen_batch");
        let cfg = EngineConfig {
            seal_blocks: 8,
            unfinalized_window: 4,
            compact_fanin: 4,
            ..EngineConfig::default()
        };
        let (eng, _) = Engine::open(&dir, 1, cfg).unwrap();
        let k = hash_tag_addr(TAG_TX_FROM, &[0x42; 20]);
        let mut hashes = HashMap::new();
        hashes.insert(0u64, mk_hash(0, 1));
        let mut prev = hashes[&0];
        for b in 1..=30u64 {
            let posts = if b % 2 == 0 { vec![(k, 0), (k, 2)] } else { vec![] };
            let ev = mk_ev(b, 1, prev, true, 3, posts);
            prev = ev.block_hash;
            hashes.insert(b, ev.block_hash);
            eng.push_block(ev).unwrap();
        }
        let clauses = vec![vec![k]];
        assert_eq!(eng.query_candidates_checked(&clauses, 0, 0, false, false, |n| hashes.get(&n).copied()).unwrap(), vec![]);
        let full_asc = eng.query_candidates_checked(&clauses, 0, 30, false, true, |n| hashes.get(&n).copied()).unwrap();
        let full_desc = eng.query_candidates_checked(&clauses, 0, 30, true, true, |n| hashes.get(&n).copied()).unwrap();
        assert_eq!(full_asc.len(), 30);
        assert_eq!(full_desc.len(), 30);

        for max_blocks in [1usize, 2, 5, 15, 32] {
            for desc in [false, true] {
                let want = if desc { &full_desc } else { &full_asc };
                let mut got = Vec::new();
                let (mut cur_lo, mut cur_hi) = (0u64, 30u64);
                let mut batches = 0usize;
                loop {
                    batches += 1;
                    let (chunk, last_blk, has_more) = eng
                        .query_candidates_batch_checked(&clauses, cur_lo, cur_hi, desc, true, max_blocks, |n| hashes.get(&n).copied())
                        .unwrap();
                    got.extend(chunk);
                    if !has_more {
                        break;
                    }
                    if desc {
                        cur_hi = last_blk - 1;
                    } else {
                        cur_lo = last_blk + 1;
                    }
                }
                assert_eq!(&got, want, "desc={desc} max_blocks={max_blocks}");
                if max_blocks == 1 {
                    assert_eq!(batches, 15);
                }
                if max_blocks == 15 {
                    assert_eq!(batches, 1);
                }
            }
        }
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn invalid_anchor_prevents_open() {
        let dir = tmp_dir("invalid_anchor");
        let path = dir.join("anchor.json");
        save_anchor(&dir, 4, mk_hash(4, 1)).unwrap();
        let raw = fs::read(&path).unwrap();
        for len in [raw.len() / 2, raw.len() - 1] {
            fs::write(&path, &raw[..len]).unwrap();
            assert!(Engine::open(&dir, 1, EngineConfig::default()).is_err());
            assert!(Engine::open_readonly(&dir, EngineConfig::default()).is_err());
            let cfg = EngineConfig::default().tiered();
            assert!(TieredStore::open(&dir, 1, Some((0, mk_hash(0, 1))), cfg).is_err());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn cdn_snapshot_anchor_and_mixed_live_query() {
        let dir = tmp_dir("cdn_mixed");
        let addr_a = [0xa1; 20];
        let addr_b = [0xb2; 20];
        let t0 = [0x11; 32];
        let t1 = [0x22; 32];

        // Build a hashless CDN segment for blocks 0..=4 with HIST_FLAG_UNTYPED_TOPICS | HIST_FLAG_NO_TX (no .blk).
        // Block 2 tx 1: log(addr_a, t0, t1), trace(from=addr_b).
        let mut shard_pairs: Vec<Vec<(u64, u32)>> = (0..256).map(|_| Vec::new()).collect();
        let tx_cum = vec![0u32, 0, 2, 4, 6, 8]; // blocks 0..=4: 0,2,2,2,2 txs; block 2 tx 1 = local_tx 3.
        for h in [
            hash_tag_addr(TAG_LOG_ADDR, &addr_a),
            hash_tag_topic_any(&t0),
            hash_tag_topic_any(&t1),
            hash_tag_addr(TAG_TRACE_FROM, &addr_b),
        ] {
            shard_pairs[(h & 0xff) as usize].push((h, 3));
        }
        let traced_bits = vec![0x1fu8]; // blocks 0..=4 all traced
        let _seg = HistorySegment::build_from_sharded_stream(
            &dir,
            1,
            0,
            4,
            HIST_FLAG_UNTYPED_TOPICS | HIST_FLAG_NO_TX,
            &[0u8; 32],
            &tx_cum,
            &traced_bits,
            None,
            |outer, out| {
                *out = std::mem::take(&mut shard_pairs[outer]);
                Ok(())
            },
        )
        .unwrap();
        let m = Manifest { next_gen: 2, live_gen: 0, seg_gens: vec![1] };
        let lock = mmap::DirLock::try_acquire(&dir.join(".lock")).unwrap();
        assert!(matches!(m.save_atomic(&dir, &lock), tiered::ManifestCommit::Durable));
        drop(lock);

        let mut hashes: HashMap<u64, [u8; 32]> = (0..=8).map(|b| (b, mk_hash(b, 1))).collect();
        let cfg = EngineConfig { seal_blocks: 2, unfinalized_window: 1, ..EngineConfig::default() };
        save_anchor(&dir, 3, hashes[&3]).unwrap();
        assert!(Engine::open(&dir, 0, cfg).is_err());
        clear_anchor(&dir);
        {
            let (waiting, _) = Engine::open(&dir, 0, cfg).unwrap();
            assert_eq!(waiting.reconcile(3, |_| None).unwrap(), 5);
        }
        let (eng, _) = Engine::open(&dir, 0, cfg).unwrap();
        assert_eq!(eng.indexed_range(), Some((0, 4)));

        // Unanchored CDN snapshot fails closed until Reconcile pins anchor.json.
        assert!(!eng.covers_range(0, 4, false, |n| hashes.get(&n).copied()));
        assert_eq!(eng.reconcile(8, |n| hashes.get(&n).copied()).unwrap(), 5);
        assert_eq!(read_anchor(&dir), Some((4, hashes[&4])));
        assert!(eng.covers_range(0, 4, true, |n| hashes.get(&n).copied()));

        // Push live blocks 5..=8 (5..=6 seal into hashed seg, 7..=8 remain in live RAM).
        // Block 6 tx 0 (sealed) and block 8 tx 1 (live) emit the same log & tx/trace keys.
        for b in 5..=8u64 {
            let mut posts = Vec::new();
            if b == 6 || b == 8 {
                let ti = if b == 6 { 0 } else { 1 };
                posts.push((hash_tag_addr(TAG_LOG_ADDR, &addr_a), ti));
                posts.push((hash_tag_addr_t0(&addr_a, &t0), ti));
                posts.push((hash_tag_t0_ti(TAG_LOG_T0_T1, &t0, &t1), ti));
                posts.push((hash_tag_topic(0, &t0), ti));
                posts.push((hash_tag_topic(1, &t1), ti));
                posts.push((hash_tag_addr(TAG_TX_FROM, &addr_b), ti));
                posts.push((hash_tag_addr(TAG_TRACE_FROM, &addr_b), ti));
                posts.push((hash_tag_addr(TAG_ETH_OUT, &addr_b), ti));
            }
            eng.push_block(mk_ev(b, 1, hashes[&(b - 1)], true, 2, posts)).unwrap();
        }
        assert!(eng.segment_count() >= 2);

        let want = vec![
            BlockTx { block_num: 2, tx_index: 1 },
            BlockTx { block_num: 6, tx_index: 0 },
            BlockTx { block_num: 8, tx_index: 1 },
        ];
        let mut want_desc = want.clone();
        want_desc.reverse();
        let topics = vec![Some(vec![t0]), Some(vec![t1])];

        for desc in [false, true] {
            let exp = if desc { &want_desc } else { &want };
            let (logs, _, _) = eng
                .query_candidates_batch_plan_checked(
                    |fl, _| build_log_clauses(fl, Some(&[addr_a]), &topics),
                    0, 8, desc, false, 64, |n| hashes.get(&n).copied(),
                )
                .unwrap();
            assert_eq!(&logs, exp);
            let (txs, _, _) = eng
                .query_candidates_batch_plan_checked(
                    |fl, tr| build_tx_clauses(fl, tr, Some(&[addr_b]), None, None),
                    0, 8, desc, false, 64, |n| hashes.get(&n).copied(),
                )
                .unwrap();
            assert_eq!(&txs, exp);
            let (xfers, _, _) = eng
                .query_candidates_batch_plan_checked(
                    |fl, _| build_frame_clauses(fl, true, Some(&[addr_b]), None, None),
                    0, 8, desc, true, 64, |n| hashes.get(&n).copied(),
                )
                .unwrap();
            assert_eq!(&xfers, exp);
        }

        // Reorg at block 5 preserves CDN snapshot 0..=4.
        hashes.insert(5, mk_hash(5, 2));
        assert_eq!(eng.reconcile(5, |n| hashes.get(&n).copied()).unwrap(), 5);
        assert_eq!(eng.indexed_range(), Some((0, 4)));

        // Fork below anchor (block 4 mismatch) rejects reads and resets on Reconcile.
        hashes.insert(4, mk_hash(4, 9));
        assert!(!eng.covers_range(0, 4, false, |n| hashes.get(&n).copied()));
        assert_eq!(eng.reconcile(5, |n| hashes.get(&n).copied()).unwrap(), 0);
        assert_eq!(eng.indexed_range(), None);
        assert_eq!(read_anchor(&dir), None);

        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }

    fn parse_hex_arr<const N: usize>(s: &str) -> [u8; N] {
        let mut out = [0u8; N];
        let b = s.as_bytes();
        for i in 0..N {
            out[i] = (hex_nibble(b[i * 2]).unwrap() << 4) | hex_nibble(b[i * 2 + 1]).unwrap();
        }
        out
    }

    #[test]
    fn engine_cross_open_env_fixture() {
        let Some(dir_os) = std::env::var_os("MIP16_CROSS_DIR") else {
            return;
        };
        let dir = Path::new(&dir_os);
        let eng = Engine::open_readonly(dir, EngineConfig::default()).unwrap();
        eng.verify_integrity().unwrap();
        let (lo, hi) = eng.indexed_range().expect("non-empty cross fixture");
        assert!(hi >= lo);
        if let (Ok(q_raw), Ok(b_raw)) = (fs::read_to_string(dir.join("queries.txt")), fs::read_to_string(dir.join("blocks.txt"))) {
            let mut hashes = HashMap::<u64, [u8; 32]>::new();
            for line in b_raw.lines() {
                let mut it = line.split_whitespace();
                let (Some(bn), Some(h)) = (it.next(), it.next()) else { continue };
                hashes.insert(bn.parse().unwrap(), parse_hex_arr::<32>(h));
            }
            let mut checked = 0usize;
            for line in q_raw.lines() {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    continue;
                }
                let p: Vec<&str> = line.split_whitespace().collect();
                let kind = p[0];
                let q_lo: u64 = p[1].parse().unwrap();
                let q_hi: u64 = p[2].parse().unwrap();
                let desc = p[3] == "1";
                let arg = p[4];
                let mut want = Vec::new();
                if p[5] != "-" {
                    for pair in p[5].split(',') {
                        let (b, t) = pair.split_once(':').unwrap();
                        want.push(BlockTx { block_num: b.parse().unwrap(), tx_index: t.parse().unwrap() });
                    }
                }
                let (got, _, _) = match kind {
                    "log" => {
                        let parts: Vec<&str> = arg.split(':').collect();
                        let addr = parse_hex_arr::<20>(parts[0]);
                        let t0 = parse_hex_arr::<32>(parts[1]);
                        let t1 = parse_hex_arr::<32>(parts[2]);
                        let topics = vec![Some(vec![t0]), Some(vec![t1])];
                        eng.query_candidates_batch_plan_checked(
                            |fl, _| build_log_clauses(fl, Some(&[addr]), &topics),
                            q_lo, q_hi, desc, false, 64, |n| hashes.get(&n).copied(),
                        ).unwrap_or_else(|| panic!("query rejected: {line}"))
                    }
                    "tx" => {
                        let from = parse_hex_arr::<20>(arg);
                        eng.query_candidates_batch_plan_checked(
                            |fl, tr| build_tx_clauses(fl, tr, Some(&[from]), None, None),
                            q_lo, q_hi, desc, false, 64, |n| hashes.get(&n).copied(),
                        ).unwrap_or_else(|| panic!("query rejected: {line}"))
                    }
                    _ => {
                        let from = parse_hex_arr::<20>(arg);
                        eng.query_candidates_batch_plan_checked(
                            |fl, _| build_frame_clauses(fl, true, Some(&[from]), None, None),
                            q_lo, q_hi, desc, true, 64, |n| hashes.get(&n).copied(),
                        ).unwrap_or_else(|| panic!("query rejected: {line}"))
                    }
                };
                assert_eq!(got, want, "cross query mismatch: {line}");
                checked += 1;
            }
            assert!(checked > 0);
        }
    }

    #[test]
    fn engine_set_start_block_if_empty() {
        let dir = tmp_dir("set_start_empty");
        let (eng, _) = Engine::open(&dir, 1, EngineConfig::default()).unwrap();
        assert_eq!(eng.indexed_range(), None);
        eng.set_start_block_if_empty(50);
        assert_eq!(eng.reconcile(60, |_| None).unwrap(), 50);
        // Smaller start is ignored.
        eng.set_start_block_if_empty(10);
        assert_eq!(eng.reconcile(60, |_| None).unwrap(), 50);
        // Push block 50; subsequent set_start_block_if_empty must be a no-op.
        eng.push_block(BlockEvent {
            block_num: 50,
            block_hash: mk_hash(50, 1),
            parent_hash: mk_hash(49, 1),
            miner: [0u8; 20],
            timestamp: 1000,
            traced: true,
            tx_count: 0,
            postings: vec![],
        })
        .unwrap();
        eng.set_start_block_if_empty(100);
        assert_eq!(eng.indexed_range(), Some((50, 50)));
        drop(eng);
        let _ = fs::remove_dir_all(&dir);
    }
}
