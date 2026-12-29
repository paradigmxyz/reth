//! MIP-16 (`eth_queryBlocks`, `eth_queryTransactions`, `eth_queryLogs`,
//! `eth_queryTraces`, `eth_queryTransfers`) RPC implementation for Reth backed by
//! the standalone `HMAN0002` / `HIST0003` / `LVWL0003` tiered index.

#![allow(missing_docs, missing_debug_implementations)]

pub mod index;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_consensus::BlockHeader;
use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::{hex, Address, B256, U256};
use alloy_rpc_types_eth::TransactionInfo;
use alloy_rpc_types_trace::parity::{Action, LocalizedTransactionTrace, TraceOutput};
use evm2_inspectors::tracing::{types::CallTraceNode, TracingInspectorConfig};
use jsonrpsee::{core::RpcResult, types::ErrorObjectOwned};
use reth_storage_api::{
    BlockHashReader, BlockIdReader, BlockNumReader, HeaderProvider, StateProviderFactory,
};
use reth_rpc_api::Mip16ApiServer;
use reth_rpc_eth_api::{
    helpers::{EthBlocks, TraceExt},
    FullEthApiTypes,
};
use serde_json::{json, Map, Value};
use tracing::{info, warn};

use self::index::{
    build_frame_clauses, build_log_clauses, build_tx_clauses, hash_tag_addr, hash_tag_addr_sel,
    hash_tag_addr_t0, hash_tag_t0_ti, hash_tag_topic, BlockEvent, BlockTx, Engine, EngineConfig,
    TAG_ETH_IN, TAG_ETH_OUT, TAG_INT_ETH_IN, TAG_INT_ETH_OUT, TAG_LOG_ADDR, TAG_LOG_T0_T1,
    TAG_LOG_T0_T2, TAG_TRACE_FROM, TAG_TRACE_TO, TAG_TRACE_TO_SEL, TAG_TX_ETH_IN, TAG_TX_ETH_OUT,
    TAG_TX_FROM, TAG_TX_TO, TAG_TX_TO_SEL,
};

const DEFAULT_MAX_OBJECTS: usize = 10_000;

fn rpc_err(code: i32, msg: impl Into<String>) -> ErrorObjectOwned {
    ErrorObjectOwned::owned(code, msg.into(), None::<()>)
}

fn inv(msg: impl Into<String>) -> ErrorObjectOwned {
    rpc_err(-32602, msg)
}

fn unavail(msg: impl Into<String>) -> ErrorObjectOwned {
    rpc_err(-32001, msg)
}

fn limit_exceeded(msg: impl Into<String>) -> ErrorObjectOwned {
    rpc_err(-32005, msg)
}

fn internal_err(msg: impl Into<String>) -> ErrorObjectOwned {
    rpc_err(-32603, msg)
}

// --- Standalone HIST0003/LVWL0003 Indexer ---

pub struct Mip16Indexer {
    engine: Engine,
    sync_task: Mutex<Option<tokio::task::AbortHandle>>,
}

impl Mip16Indexer {
    pub fn open<P: BlockNumReader>(dir: &Path, _provider: &P) -> std::io::Result<Self> {
        let (engine, recovered) = Engine::open(dir, 1, EngineConfig::default())?;
        if recovered {
            info!(dir = %dir.display(), "MIP-16 index recovered from live.wal");
        }
        Ok(Self { engine, sync_task: Mutex::new(None) })
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn mark_clean(&self) {
        let _ = self.engine.mark_clean();
    }
}

impl Drop for Mip16Indexer {
    fn drop(&mut self) {
        if let Some(h) = self.sync_task.lock().unwrap().take() {
            h.abort();
        }
        let _ = self.engine.mark_clean();
    }
}

/// MIP-16 RPC handler wrapping Reth's `EthApi` and optional standalone `HIST0003`/`LVWL0003` index.
pub struct Mip16Api<Eth> {
    eth: Eth,
    indexer: Option<Arc<Mip16Indexer>>,
}

impl<Eth> std::fmt::Debug for Mip16Api<Eth> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mip16Api").finish_non_exhaustive()
    }
}

impl<Eth> Clone for Mip16Api<Eth>
where
    Eth: Clone,
{
    fn clone(&self) -> Self {
        Self { eth: self.eth.clone(), indexer: self.indexer.clone() }
    }
}

impl<Eth> Mip16Api<Eth>
where
    Eth: TraceExt + EthBlocks + FullEthApiTypes + Clone + Send + Sync + 'static,
{
    /// Creates a new `Mip16Api`, optionally opening the `HIST0003`/`LVWL0003` index when
    /// `RETH_MIP16_DIR` is set.
    pub fn new(eth: Eth) -> Self {
        let dir = std::env::var_os("RETH_MIP16_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::with_dir(eth, dir)
    }

    /// Creates a new `Mip16Api` with an explicit optional index directory.
    pub fn with_dir(eth: Eth, dir: Option<PathBuf>) -> Self {
        let indexer = dir.and_then(|d| match Mip16Indexer::open(&d, eth.provider()) {
            Ok(idx) => Some(Arc::new(idx)),
            Err(e) => {
                warn!(dir = %d.display(), "Failed to open MIP-16 index: {e}");
                None
            }
        });
        let api = Self { eth: eth.clone(), indexer: indexer.clone() };
        if let Some(idx) = indexer {
            let weak_idx = Arc::downgrade(&idx);
            let sync_api = Self { eth, indexer: None };
            let handle = tokio::task::spawn(async move {
                let mut interval = tokio::time::interval(Duration::from_millis(500));
                loop {
                    interval.tick().await;
                    let Some(live_idx) = weak_idx.upgrade() else {
                        break;
                    };
                    sync_api.sync_index(&live_idx).await;
                }
            });
            *idx.sync_task.lock().unwrap() = Some(handle.abort_handle());
        }
        api
    }

    #[cfg(test)]
    fn with_indexer_for_test(eth: Eth, indexer: Option<Arc<Mip16Indexer>>) -> Self {
        Self { eth, indexer }
    }

    async fn sync_index(&self, idx: &Mip16Indexer) {
        let Ok(head_num) = self.eth.provider().best_block_number() else {
            return;
        };
        let prev_range = idx.engine.indexed_range();
        let mut next_num = match idx.engine.reconcile(head_num, |n| {
            self.eth.provider().block_hash(n).ok().flatten().map(|h| h.0)
        }) {
            Ok(n) => n,
            Err(e) => {
                warn!("MIP-16 reconcile failed: {e}");
                return;
            }
        };
        let mut dirty = idx.engine.indexed_range() != prev_range;
        if head_num > 0 && next_num <= head_num {
            if idx.engine.indexed_range().is_none() {
                let mut start = next_num;
                let Ok(earliest) = self.eth.provider().earliest_block_number() else {
                    return;
                };
                start = start.max(earliest);
                let block_ready = async |bn: u64| -> Result<bool, ()> {
                    // A run of empty blocks can precede pruned receipts.
                    // Distinguish confirmed pruning (`Ok(false)`) from transient read errors (`Err(())`).
                    for n in bn..=head_num {
                        let block = match self.load_rpc_block_json(n, false).await {
                            Ok(Some(b)) => b,
                            Ok(None) => return Ok(false),
                            Err(_) => return Err(()),
                        };
                        let Some(txs) = block.get("transactions").and_then(Value::as_array) else {
                            return Err(());
                        };
                        if txs.is_empty() {
                            continue;
                        }
                        let Some(hash) = block
                            .get("hash")
                            .and_then(Value::as_str)
                            .and_then(|s| s.parse::<B256>().ok())
                            .filter(|h| !h.is_zero())
                        else {
                            return Err(());
                        };
                        return match self.load_rpc_receipts_opt(hash).await {
                            Ok(Some(rcs)) => Ok(rcs.len() == txs.len()),
                            Ok(None) => Ok(false),
                            Err(_) => Err(()),
                        };
                    }
                    Ok(true)
                };
                if start <= head_num {
                    match block_ready(start).await {
                        Ok(true) => {}
                        Err(()) => return,
                        Ok(false) => match block_ready(head_num).await {
                            Ok(true) => {
                                let (mut lo, mut hi) = (start + 1, head_num);
                                while lo < hi {
                                    let mid = lo + (hi - lo) / 2;
                                    match block_ready(mid).await {
                                        Ok(true) => hi = mid,
                                        Ok(false) => lo = mid + 1,
                                        Err(()) => return,
                                    }
                                }
                                start = lo;
                            }
                            Ok(false) | Err(()) => return,
                        },
                    }
                }
                if start != next_num {
                    idx.engine.set_start_block_if_empty(start);
                    next_num = start;
                }
            }
            for n in next_num..=head_num {
                let Ok(Some(blk_val)) = self.load_rpc_block_json(n, true).await else {
                    break;
                };
                let Some(bhash) = blk_val
                    .get("hash")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<B256>().ok())
                    .filter(|h| !h.is_zero())
                else {
                    break;
                };
                let Some(parent_hash) = blk_val
                    .get("parentHash")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<B256>().ok())
                else {
                    break;
                };
                let txs = blk_val
                    .get("transactions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let receipts = if txs.is_empty() {
                    Vec::new()
                } else {
                    match self.load_rpc_receipts_opt(bhash).await {
                        Ok(Some(rcs)) if rcs.len() == txs.len() => rcs,
                        _ => {
                            warn!(block = n, "MIP-16 incomplete or mismatched receipts, deferring block");
                            break;
                        }
                    }
                };
                let mut traces = Vec::new();
                let mut traced_ok = txs.is_empty();
                if !txs.is_empty() {
                    if let Ok(tr) = self.trace_block_parity(n, bhash).await {
                        if !tr.is_empty() {
                            traces = tr;
                            traced_ok = true;
                        }
                    }
                }
                let miner = blk_val
                    .get("miner")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<Address>().ok())
                    .map(|a| a.0.0)
                    .unwrap_or([0u8; 20]);
                let timestamp = blk_val
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|s| s.strip_prefix("0x"))
                    .and_then(|s| u64::from_str_radix(s, 16).ok())
                    .unwrap_or(0);
                // Confirm the pinned block hash is still canonical before committing to the index.
                if self.eth.provider().block_hash(n).ok().flatten() != Some(bhash) {
                    break;
                }
                let ev = extract_block_postings(
                    n, bhash, parent_hash, miner, timestamp, traced_ok, &txs, &receipts, &traces,
                );
                if let Err(e) = idx.engine.push_block(ev) {
                    warn!(block = n, "MIP-16 push_block failed: {e}");
                    break;
                }
                dirty = true;
            }
        }
        if dirty {
            idx.mark_clean();
        }
    }

    async fn load_rpc_block_json(&self, n: u64, full: bool) -> RpcResult<Option<Value>> {
        let blk = self
            .eth
            .rpc_block(BlockId::number(n), full)
            .await
            .map_err(|e| internal_err(format!("{e:?}")))?;
        match blk {
            Some(b) => Ok(Some(serde_json::to_value(b).map_err(|e| internal_err(e.to_string()))?)),
            None => Ok(None),
        }
    }

    async fn load_rpc_receipts_opt(&self, bhash: B256) -> RpcResult<Option<Vec<Value>>> {
        let rcs = self
            .eth
            .block_receipts(BlockId::Hash(bhash.into()))
            .await
            .map_err(|e| internal_err(format!("{e:?}")))?;
        match rcs {
            Some(list) => {
                let vals: RpcResult<Vec<Value>> = list
                    .into_iter()
                    .map(|r| serde_json::to_value(r).map_err(|e| internal_err(e.to_string())))
                    .collect();
                let vals = vals?;
                validate_receipts_block_hash(bhash, &vals)?;
                Ok(Some(vals))
            }
            None => Ok(None),
        }
    }

    async fn require_rpc_receipts(
        &self,
        n: u64,
        bhash: B256,
        expected_txs: usize,
    ) -> RpcResult<Vec<Value>> {
        if expected_txs == 0 {
            return Ok(Vec::new());
        }
        let rcs = self
            .load_rpc_receipts_opt(bhash)
            .await?
            .ok_or_else(|| unavail(format!("receipts for block {n} unavailable")))?;
        if rcs.len() != expected_txs {
            return Err(unavail(format!("incomplete receipts for block {n}")));
        }
        Ok(rcs)
    }

    async fn trace_block_parity(
        &self,
        n: u64,
        bhash: B256,
    ) -> RpcResult<Vec<(LocalizedTransactionTrace, u64, Vec<u8>)>> {
        let bid = BlockId::Hash(bhash.into());
        let traces = self
            .eth
            .trace_block_with(
                bid,
                None,
                TracingInspectorConfig {
                    record_precompile_calls: false,
                    ..TracingInspectorConfig::default_parity()
                },
                |tx_info, ctx| {
                    let arena = ctx.take_inspector().into_traces();
                    Ok(build_mip16_traces(arena.nodes(), tx_info))
                },
            )
            .await
            .map_err(|e| {
                let msg = format!("{e:?}");
                let lower = msg.to_ascii_lowercase();
                if lower.contains("limit")
                    || lower.contains("too large")
                    || lower.contains("exceeded")
                    || lower.contains("timeout")
                {
                    limit_exceeded(format!("trace query budget exceeded at block {n}: {msg}"))
                } else if msg.contains("NotFound") || msg.contains("Missing") {
                    unavail(format!("state unavailable for block {n}: {msg}"))
                } else {
                    internal_err(msg)
                }
            })?;
        let out = extract_trace_block_result(n, traces)?;
        validate_traces_block_hash(bhash, &out)?;
        Ok(out)
    }

    fn query_candidates_batch_plan_checked<P>(
        &self,
        plan: P,
        lo: u64,
        hi: u64,
        desc: bool,
        need_traces: bool,
        max_blocks: usize,
    ) -> Option<(Vec<BlockTx>, u64, bool)>
    where
        P: FnMut(u32, bool) -> Option<Vec<Vec<u64>>>,
    {
        let idx = self.indexer.as_ref()?;
        idx.engine().query_candidates_batch_plan_checked(
            plan,
            lo,
            hi,
            desc,
            need_traces,
            max_blocks,
            |n| self.eth.provider().block_hash(n).ok().flatten().map(|h| h.0),
        )
    }

    fn load_block_ref(&self, n: u64) -> RpcResult<BlockRef> {
        let hdr = self
            .eth
            .provider()
            .sealed_header(n)
            .map_err(|e| internal_err(e.to_string()))?
            .ok_or_else(|| unavail(format!("header {n} unavailable")))?;
        Ok(BlockRef { number: n, hash: hdr.hash(), parent_hash: hdr.parent_hash() })
    }

    fn verify_canonical(
        &self,
        from_ref: BlockRef,
        to_ref: BlockRef,
        cur_ref: BlockRef,
        touched: &HashMap<u64, B256>,
    ) -> RpcResult<()> {
        let check = |bn: u64, want: B256| -> RpcResult<()> {
            let cur = self
                .eth
                .provider()
                .block_hash(bn)
                .map_err(|e| internal_err(e.to_string()))?;
            if cur != Some(want) {
                return Err(unavail("query range changed during execution"));
            }
            Ok(())
        };
        check(from_ref.number, from_ref.hash)?;
        if to_ref.number != from_ref.number {
            check(to_ref.number, to_ref.hash)?;
        } else if to_ref.hash != from_ref.hash {
            return Err(unavail("query range changed during execution"));
        }
        if cur_ref.number != from_ref.number && cur_ref.number != to_ref.number {
            check(cur_ref.number, cur_ref.hash)?;
        }
        for (&bn, &h) in touched {
            check(bn, h)?;
        }
        Ok(())
    }

    fn resolve_range(&self, req: &QueryRequest) -> RpcResult<(BlockRef, BlockRef)> {
        let head = self
            .eth
            .provider()
            .best_block_number()
            .map_err(|e| internal_err(e.to_string()))?;
        let earliest = self
            .eth
            .provider()
            .earliest_block_number()
            .map_err(|e| internal_err(e.to_string()))?;

        let resolve_one = |b: Option<BlockBound>, def: u64| -> RpcResult<BlockRef> {
            let n = match b {
                None => def,
                Some(BlockBound::Earliest) => earliest,
                Some(BlockBound::Latest) => head,
                Some(BlockBound::Safe) => self
                    .eth
                    .provider()
                    .block_number_for_id(BlockId::Number(BlockNumberOrTag::Safe))
                    .map_err(|e| internal_err(e.to_string()))?
                    .ok_or_else(|| unavail("safe block unavailable"))?,
                Some(BlockBound::Finalized) => self
                    .eth
                    .provider()
                    .block_number_for_id(BlockId::Number(BlockNumberOrTag::Finalized))
                    .map_err(|e| internal_err(e.to_string()))?
                    .ok_or_else(|| unavail("finalized block unavailable"))?,
                Some(BlockBound::Number(n)) => {
                    if n > head {
                        return Err(unavail(format!("block {n} exceeds head {head}")));
                    }
                    n
                }
            };
            self.load_block_ref(n)
        };

        let (def_from, def_to) = if req.desc { (head, earliest) } else { (earliest, head) };
        let from_ref = resolve_one(req.from, def_from)?;
        let to_ref = resolve_one(req.to, def_to)?;
        if (!req.desc && from_ref.number > to_ref.number)
            || (req.desc && from_ref.number < to_ref.number)
        {
            return Err(inv(format!("inverted block range {}..{}", from_ref.number, to_ref.number)));
        }
        Ok((from_ref, to_ref))
    }

    async fn check_history_range(
        &self,
        lo: u64,
        hi: u64,
        need_body: bool,
        need_receipts: bool,
        need_state: bool,
    ) -> RpcResult<()> {
        if hi == 0 || (!need_body && !need_receipts && !need_state) {
            return Ok(());
        }
        let probe_lo = lo.max(1);
        let earliest = self
            .eth
            .provider()
            .earliest_block_number()
            .map_err(|e| internal_err(e.to_string()))?;
        if earliest > 1 && probe_lo < earliest {
            return Err(unavail(format!("history before block {earliest} unavailable")));
        }
        let probe = async |bn: u64| -> RpcResult<()> {
            let blk = self
                .load_rpc_block_json(bn, false)
                .await?
                .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
            let bh = parse_block_hash_field(&blk, bn)?;
            if need_receipts {
                let tx_cnt = blk
                    .get("transactions")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if tx_cnt == 0 {
                    // An empty low endpoint can precede pruned receipts; probe the first non-empty block.
                    if bn == probe_lo {
                        for cur_bn in (bn + 1)..=hi {
                            let next_blk = self
                                .load_rpc_block_json(cur_bn, false)
                                .await?
                                .ok_or_else(|| unavail(format!("block {cur_bn} unavailable")))?;
                            let n_txs = next_blk
                                .get("transactions")
                                .and_then(Value::as_array)
                                .map_or(0, Vec::len);
                            if n_txs > 0 {
                                let nbh = parse_block_hash_field(&next_blk, cur_bn)?;
                                let _ = self.require_rpc_receipts(cur_bn, nbh, n_txs).await?;
                                break;
                            }
                        }
                    }
                } else {
                    let _ = self.require_rpc_receipts(bn, bh, tx_cnt).await?;
                }
            }
            if need_state {
                let _ = self
                    .eth
                    .provider()
                    .history_by_block_number(bn - 1)
                    .map_err(|e| unavail(format!("historical state for block {bn} unavailable: {e}")))?;
            }
            Ok(())
        };
        probe(probe_lo).await?;
        if hi > probe_lo {
            probe(hi).await?;
        }
        Ok(())
    }

    async fn marshal_block(
        &self,
        n: u64,
        sel: Option<&HashSet<String>>,
    ) -> RpcResult<(Value, B256)> {
        if sel.is_some_and(|s| !s.contains("size")) {
            let hdr = self
                .eth
                .provider()
                .sealed_header(n)
                .map_err(|e| internal_err(e.to_string()))?
                .ok_or_else(|| unavail(format!("header {n} unavailable")))?;
            let bh = hdr.hash();
            let mut obj = Map::new();
            obj.insert("hash".into(), Value::String(format!("{bh:#x}")));
            obj.insert("number".into(), Value::String(format!("{:#x}", hdr.number())));
            obj.insert("parentHash".into(), Value::String(format!("{:#x}", hdr.parent_hash())));
            obj.insert("sha3Uncles".into(), Value::String(format!("{:#x}", hdr.ommers_hash())));
            obj.insert("miner".into(), Value::String(format!("{:#x}", hdr.beneficiary())));
            obj.insert("stateRoot".into(), Value::String(format!("{:#x}", hdr.state_root())));
            obj.insert("transactionsRoot".into(), Value::String(format!("{:#x}", hdr.transactions_root())));
            obj.insert("receiptsRoot".into(), Value::String(format!("{:#x}", hdr.receipts_root())));
            obj.insert("logsBloom".into(), Value::String(format!("{:#x}", hdr.logs_bloom())));
            obj.insert("difficulty".into(), Value::String(format!("{:#x}", hdr.difficulty())));
            obj.insert("gasLimit".into(), Value::String(format!("{:#x}", hdr.gas_limit())));
            obj.insert("gasUsed".into(), Value::String(format!("{:#x}", hdr.gas_used())));
            obj.insert("timestamp".into(), Value::String(format!("{:#x}", hdr.timestamp())));
            obj.insert("extraData".into(), Value::String(format!("0x{}", hex::encode(hdr.extra_data()))));
            if let Some(m) = hdr.mix_hash() {
                obj.insert("mixHash".into(), Value::String(format!("{m:#x}")));
            }
            if let Some(nc) = hdr.nonce() {
                obj.insert("nonce".into(), Value::String(format!("{nc:#x}")));
            }
            if let Some(bf) = hdr.base_fee_per_gas() {
                obj.insert("baseFeePerGas".into(), Value::String(format!("{bf:#x}")));
            }
            if let Some(wr) = hdr.withdrawals_root() {
                obj.insert("withdrawalsRoot".into(), Value::String(format!("{wr:#x}")));
            }
            if let Some(bg) = hdr.blob_gas_used() {
                obj.insert("blobGasUsed".into(), Value::String(format!("{bg:#x}")));
            }
            if let Some(ebg) = hdr.excess_blob_gas() {
                obj.insert("excessBlobGas".into(), Value::String(format!("{ebg:#x}")));
            }
            if let Some(pbr) = hdr.parent_beacon_block_root() {
                obj.insert("parentBeaconBlockRoot".into(), Value::String(format!("{pbr:#x}")));
            }
            if let Some(rh) = hdr.requests_hash() {
                obj.insert("requestsHash".into(), Value::String(format!("{rh:#x}")));
            }
            return Ok((project_obj(obj, sel), bh));
        }
        let blk = self
            .load_rpc_block_json(n, false)
            .await?
            .ok_or_else(|| unavail(format!("block {n} unavailable")))?;
        let bh = parse_block_hash_field(&blk, n)?;
        let mut obj = blk.as_object().cloned().unwrap_or_default();
        obj.remove("transactions");
        obj.remove("uncles");
        obj.remove("withdrawals");
        Ok((project_obj(obj, sel), bh))
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_response(
        &self,
        primary: &str,
        items: Vec<Value>,
        req: &QueryRequest,
        from_ref: BlockRef,
        to_ref: BlockRef,
        cursor: u64,
        mut ref_blocks: Vec<u64>,
        mut ref_txs: Vec<BlockTx>,
        mut touched: HashMap<u64, B256>,
    ) -> RpcResult<Value> {
        let mut data = Map::new();
        data.insert(primary.to_string(), Value::Array(items));

        if primary != "blocks"
            && let Some(blk_sel) = req.fields.get("blocks")
        {
            ref_blocks.sort_unstable();
            ref_blocks.dedup();
            if req.desc {
                ref_blocks.reverse();
            }
            let mut blks = Vec::with_capacity(ref_blocks.len());
            for bn in ref_blocks {
                let (bm, bh) = self.marshal_block(bn, blk_sel.as_ref()).await?;
                record_block_hash(&mut touched, bn, bh)?;
                blks.push(bm);
            }
            data.insert("blocks".to_string(), Value::Array(blks));
        }

        if primary != "transactions"
            && let Some(tx_sel) = req.fields.get("transactions")
        {
            let need_rc = needs_receipt_fields(req);
            ref_txs.sort_unstable();
            ref_txs.dedup();
            if req.desc {
                ref_txs.reverse();
            }
            let mut tx_objs = Vec::with_capacity(ref_txs.len());
            let mut cached: Option<(u64, Vec<Value>, Vec<Value>)> = None;
            for bt in ref_txs {
                if cached.as_ref().is_none_or(|c| c.0 != bt.block_num) {
                    let blk = self
                        .load_rpc_block_json(bt.block_num, true)
                        .await?
                        .ok_or_else(|| unavail(format!("block {} unavailable", bt.block_num)))?;
                    let bh = parse_block_hash_field(&blk, bt.block_num)?;
                    record_block_hash(&mut touched, bt.block_num, bh)?;
                    let txs = blk
                        .get("transactions")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let rcs = if need_rc {
                        let list = self.require_rpc_receipts(bt.block_num, bh, txs.len()).await?;
                        if let Some(rc_bh) =
                            list.first().and_then(|r| parse_block_hash_field_opt(r))
                        {
                            record_block_hash(&mut touched, bt.block_num, rc_bh)?;
                        }
                        list
                    } else {
                        Vec::new()
                    };
                    cached = Some((bt.block_num, txs, rcs));
                }
                let (_, ref txs, ref rcs) = *cached.as_ref().unwrap();
                let ti = bt.tx_index as usize;
                let Some(tx_v) = txs.get(ti) else {
                    return Err(unavail("query range changed during execution"));
                };
                tx_objs.push(merge_tx_and_receipt(tx_v, rcs.get(ti), tx_sel.as_ref()));
            }
            data.insert("transactions".to_string(), Value::Array(tx_objs));
        }

        let cur_ref = if cursor == from_ref.number {
            from_ref
        } else if cursor == to_ref.number {
            to_ref
        } else {
            self.load_block_ref(cursor)?
        };
        record_block_hash(&mut touched, cursor, cur_ref.hash)?;
        self.verify_canonical(from_ref, to_ref, cur_ref, &touched)?;

        Ok(json!({
            "data": Value::Object(data),
            "fromBlock": from_ref.to_json(),
            "toBlock": to_ref.to_json(),
            "cursorBlock": cur_ref.to_json(),
        }))
    }

    async fn query_frames_impl(
        &self,
        raw: Value,
        k: QueryKind,
        transfers_only: bool,
    ) -> RpcResult<Value> {
        let req = parse_request(&raw, k)?;
        let froms = match req.filter.get("from") {
            Some(v) => Some(parse_addresses(v)?),
            None => None,
        };
        let tos = match req.filter.get("to") {
            Some(v) => Some(parse_addresses(v)?),
            None => None,
        };
        let sels = match req.filter.get("selector") {
            Some(v) => Some(parse_selectors(v)?),
            None => None,
        };
        let include_reverted = match req.filter.get("includeReverted") {
            Some(v) => v.as_bool().ok_or_else(|| inv("includeReverted must be boolean"))?,
            None => false,
        };
        let (from_ref, to_ref) = self.resolve_range(&req)?;
        let (from, to) = (from_ref.number, to_ref.number);
        let mut touched = HashMap::new();
        let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
        let limit = limit_for(&req);
        let sel = req.fields.get(k.primary).and_then(Option::as_ref);
        let need_rc = needs_receipt_fields(&req);
        self.check_history_range(lo, hi, true, need_rc, true).await?;

        let from_raw: Option<Vec<[u8; 20]>> =
            froms.as_ref().map(|v| v.iter().map(|a| *a.as_ref()).collect());
        let to_raw: Option<Vec<[u8; 20]>> =
            tos.as_ref().map(|v| v.iter().map(|a| *a.as_ref()).collect());
        let plan = |flags: u32, _all_traced: bool| {
            build_frame_clauses(flags, transfers_only, from_raw.as_deref(), to_raw.as_deref(), sels.as_deref())
        };

        let match_frame = |ff: &FlatFrame| -> bool {
            if transfers_only
                && (ff.value.is_zero() || ff.typ == "DELEGATECALL" || ff.typ == "CALLCODE")
            {
                return false;
            }
            if let Some(ref fs) = froms
                && !fs.contains(&ff.from)
            {
                return false;
            }
            if let Some(ref ts) = tos
                && ff.to.is_none_or(|t| !ts.contains(&t))
            {
                return false;
            }
            if let Some(ref ss) = sels {
                if ff.input.len() < 4 {
                    return false;
                }
                let prefix: [u8; 4] = ff.input[0..4].try_into().unwrap();
                if !ss.contains(&prefix) {
                    return false;
                }
            }
            true
        };

        let mut items = Vec::new();
        let mut ref_blocks = Vec::new();
        let mut ref_txs = Vec::new();
        let mut cursor = to;

        let scan_block = async |bn: u64, tx_set: Option<&HashSet<u32>>| -> RpcResult<(Option<B256>, Vec<(Value, u32)>)> {
            if bn == 0 {
                return Ok((None, Vec::new()));
            }
            let bh = self
                .eth
                .provider()
                .block_hash(bn)
                .map_err(|e| internal_err(format!("{e:?}")))?
                .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
            let traces = self.trace_block_parity(bn, bh).await?;
            let frames = convert_parity_traces(&traces, include_reverted);
            let mut matched: Vec<(Value, u32)> = frames
                .into_iter()
                .filter(|ff| tx_set.is_none_or(|s| s.contains(&(ff.tx_index as u32))))
                .filter(|ff| match_frame(ff))
                .map(|ff| {
                    let ti = ff.tx_index as u32;
                    (ff.to_json(sel), ti)
                })
                .collect();
            if req.desc {
                matched.reverse();
            }
            Ok((Some(bh), matched))
        };

        let mut completed_any = false;
        let mut last_done_blk = from;

        if let Some((mut cands, mut last_blk, mut has_more)) =
            self.query_candidates_batch_plan_checked(plan, lo, hi, req.desc, true, 64)
        {
            let (mut cur_lo, mut cur_hi) = (lo, hi);
            'idx_loop: loop {
                let mut i = 0usize;
                while i < cands.len() {
                    let bn = cands[i].block_num;
                    if bn != from
                        && (!completed_any
                            || (req.desc && bn + 1 < last_done_blk)
                            || (!req.desc && bn > last_done_blk + 1))
                    {
                        completed_any = true;
                        last_done_blk = if req.desc { bn + 1 } else { bn - 1 };
                    }
                    let mut sub = HashSet::new();
                    while i < cands.len() && cands[i].block_num == bn {
                        sub.insert(cands[i].tx_index);
                        i += 1;
                    }
                    let (bh, matched) = match scan_block(bn, Some(&sub)).await {
                        Ok(v) => v,
                        Err(e) if e.code() == -32005 && completed_any => {
                            cursor = last_done_blk;
                            break 'idx_loop;
                        }
                        Err(e) => return Err(e),
                    };
                    if let Some(h) = bh {
                        record_block_hash(&mut touched, bn, h)?;
                    }
                    for (v, ti) in matched {
                        items.push(v);
                        ref_blocks.push(bn);
                        ref_txs.push(BlockTx { block_num: bn, tx_index: ti });
                    }
                    completed_any = true;
                    last_done_blk = bn;
                    cursor = bn;
                    if items.len() >= limit {
                        break;
                    }
                }
                if items.len() >= limit {
                    break;
                }
                if !has_more {
                    cursor = to;
                    break;
                }
                completed_any = true;
                last_done_blk = last_blk;
                if req.desc {
                    cur_hi = last_blk - 1;
                } else {
                    cur_lo = last_blk + 1;
                }
                let Some(next_batch) =
                    self.query_candidates_batch_plan_checked(plan, cur_lo, cur_hi, req.desc, true, 64)
                else {
                    return Err(unavail("query range changed during execution"));
                };
                (cands, last_blk, has_more) = next_batch;
            }
        } else {
            let mut cur = from;
            loop {
                let (bh, matched) = match scan_block(cur, None).await {
                    Ok(v) => v,
                    Err(e) if e.code() == -32005 && completed_any => {
                        cursor = last_done_blk;
                        break;
                    }
                    Err(e) => return Err(e),
                };
                if let Some(h) = bh {
                    record_block_hash(&mut touched, cur, h)?;
                }
                for (v, ti) in matched {
                    items.push(v);
                    ref_blocks.push(cur);
                    ref_txs.push(BlockTx { block_num: cur, tx_index: ti });
                }
                completed_any = true;
                last_done_blk = cur;
                cursor = cur;
                if items.len() >= limit || cur == to {
                    break;
                }
                cur = if req.desc { cur - 1 } else { cur + 1 };
            }
        }

        self.finish_response(k.primary, items, &req, from_ref, to_ref, cursor, ref_blocks, ref_txs, touched).await
    }
}

impl<Eth> Mip16ApiServer for Mip16Api<Eth>
where
    Eth: TraceExt + EthBlocks + FullEthApiTypes + Clone + Send + Sync + 'static,
{
    async fn query_blocks(&self, raw: Value) -> RpcResult<Value> {
        let req = parse_request(&raw, KIND_BLOCKS)?;
        let miners = match req.filter.get("miner") {
            Some(v) => Some(parse_addresses(v)?),
            None => None,
        };
        let (from_ref, to_ref) = self.resolve_range(&req)?;
        let (from, to) = (from_ref.number, to_ref.number);
        let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
        let mut touched = HashMap::new();
        let limit = limit_for(&req);
        let sel = req.fields.get("blocks").and_then(Option::as_ref);
        if sel.is_none_or(|s| s.contains("size")) {
            self.check_history_range(lo, hi, true, false, false).await?;
        }
        let mut items = Vec::new();
        let mut cursor;
        let mut cur = from;
        loop {
            let hdr = self
                .eth
                .provider()
                .sealed_header(cur)
                .map_err(|e| internal_err(e.to_string()))?
                .ok_or_else(|| unavail(format!("header {cur} unavailable")))?;
            record_block_hash(&mut touched, cur, hdr.hash())?;
            if miners.as_ref().is_none_or(|ms| ms.contains(&hdr.beneficiary())) {
                let (bm, bh) = self.marshal_block(cur, sel).await?;
                record_block_hash(&mut touched, cur, bh)?;
                items.push(bm);
            }
            cursor = cur;
            if items.len() >= limit || cur == to {
                break;
            }
            cur = if req.desc { cur - 1 } else { cur + 1 };
        }
        self.finish_response("blocks", items, &req, from_ref, to_ref, cursor, vec![], vec![], touched).await
    }

    async fn query_transactions(&self, raw: Value) -> RpcResult<Value> {
        let req = parse_request(&raw, KIND_TRANSACTIONS)?;
        let froms = match req.filter.get("from") {
            Some(v) => Some(parse_addresses(v)?),
            None => None,
        };
        let tos = match req.filter.get("to") {
            Some(v) => Some(parse_addresses(v)?),
            None => None,
        };
        let sels = match req.filter.get("selector") {
            Some(v) => Some(parse_selectors(v)?),
            None => None,
        };
        let (from_ref, to_ref) = self.resolve_range(&req)?;
        let (from, to) = (from_ref.number, to_ref.number);
        let mut touched = HashMap::new();
        let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
        let limit = limit_for(&req);
        let sel = req.fields.get("transactions").and_then(Option::as_ref);
        let need_rc = needs_receipt_fields(&req);
        self.check_history_range(lo, hi, true, need_rc, false).await?;

        let from_raw: Option<Vec<[u8; 20]>> =
            froms.as_ref().map(|v| v.iter().map(|a| *a.as_ref()).collect());
        let to_raw: Option<Vec<[u8; 20]>> =
            tos.as_ref().map(|v| v.iter().map(|a| *a.as_ref()).collect());
        let plan = |flags: u32, all_traced: bool| {
            build_tx_clauses(flags, all_traced, from_raw.as_deref(), to_raw.as_deref(), sels.as_deref())
        };

        let match_tx = |tx: &Value, _rc: Option<&Value>| -> bool {
            if let Some(ref fs) = froms {
                let f = tx.get("from").and_then(Value::as_str).and_then(|s| s.parse::<Address>().ok());
                if f.is_none_or(|a| !fs.contains(&a)) {
                    return false;
                }
            }
            if let Some(ref ts) = tos {
                let to_addr = tx
                    .get("to")
                    .and_then(Value::as_str)
                    .and_then(|s| s.parse::<Address>().ok());
                if to_addr.is_none_or(|a| !ts.contains(&a)) {
                    return false;
                }
            }
            if let Some(ref ss) = sels {
                let inp = tx.get("input").and_then(Value::as_str).unwrap_or("");
                let hex_str = inp.strip_prefix("0x").unwrap_or("");
                if hex_str.len() < 8 {
                    return false;
                }
                let Ok(b) = hex::decode(&hex_str[..8]) else {
                    return false;
                };
                let prefix: [u8; 4] = b.try_into().unwrap();
                if !ss.contains(&prefix) {
                    return false;
                }
            }
            true
        };

        let mut items = Vec::new();
        let mut ref_blocks = Vec::new();
        let mut cursor = to;

        if let Some((mut cands, mut last_blk, mut has_more)) =
            self.query_candidates_batch_plan_checked(plan, lo, hi, req.desc, false, 64)
        {
            let (mut cur_lo, mut cur_hi) = (lo, hi);
            loop {
                let mut i = 0usize;
                while i < cands.len() {
                    let bn = cands[i].block_num;
                    let mut j = i;
                    while j < cands.len() && cands[j].block_num == bn {
                        j += 1;
                    }
                    let blk = self
                        .load_rpc_block_json(bn, true)
                        .await?
                        .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
                    let bh = parse_block_hash_field(&blk, bn)?;
                    record_block_hash(&mut touched, bn, bh)?;
                    let txs = blk
                        .get("transactions")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let rcs = if need_rc {
                        let list = self.require_rpc_receipts(bn, bh, txs.len()).await?;
                        if let Some(rc_bh) = list.first().and_then(|r| parse_block_hash_field_opt(r)) {
                            record_block_hash(&mut touched, bn, rc_bh)?;
                        }
                        list
                    } else {
                        Vec::new()
                    };
                    for cand in &cands[i..j] {
                        let ti = cand.tx_index as usize;
                        let Some(tx_v) = txs.get(ti) else {
                            return Err(unavail("query range changed during execution"));
                        };
                        if match_tx(tx_v, rcs.get(ti)) {
                            items.push(merge_tx_and_receipt(tx_v, rcs.get(ti), sel));
                            ref_blocks.push(bn);
                        }
                    }
                    cursor = bn;
                    if items.len() >= limit {
                        break;
                    }
                    i = j;
                }
                if items.len() >= limit {
                    break;
                }
                if !has_more {
                    cursor = to;
                    break;
                }
                if req.desc {
                    cur_hi = last_blk - 1;
                } else {
                    cur_lo = last_blk + 1;
                }
                let Some(next_batch) =
                    self.query_candidates_batch_plan_checked(plan, cur_lo, cur_hi, req.desc, false, 64)
                else {
                    return Err(unavail("query range changed during execution"));
                };
                (cands, last_blk, has_more) = next_batch;
            }
        } else {
            let mut cur = from;
            loop {
                let blk = self
                    .load_rpc_block_json(cur, true)
                    .await?
                    .ok_or_else(|| unavail(format!("block {cur} unavailable")))?;
                let bh = parse_block_hash_field(&blk, cur)?;
                record_block_hash(&mut touched, cur, bh)?;
                let txs = blk
                    .get("transactions")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if !txs.is_empty() {
                    let rcs = if need_rc {
                        let list = self.require_rpc_receipts(cur, bh, txs.len()).await?;
                        if let Some(rc_bh) =
                            list.first().and_then(|r| parse_block_hash_field_opt(r))
                        {
                            record_block_hash(&mut touched, cur, rc_bh)?;
                        }
                        list
                    } else {
                        Vec::new()
                    };
                    let indices: Vec<usize> = if req.desc {
                        (0..txs.len()).rev().collect()
                    } else {
                        (0..txs.len()).collect()
                    };
                    for ti in indices {
                        if match_tx(&txs[ti], rcs.get(ti)) {
                            items.push(merge_tx_and_receipt(&txs[ti], rcs.get(ti), sel));
                            ref_blocks.push(cur);
                        }
                    }
                }
                cursor = cur;
                if items.len() >= limit || cur == to {
                    break;
                }
                cur = if req.desc { cur - 1 } else { cur + 1 };
            }
        }

        self.finish_response("transactions", items, &req, from_ref, to_ref, cursor, ref_blocks, vec![], touched).await
    }

    async fn query_logs(&self, raw: Value) -> RpcResult<Value> {
        let req = parse_request(&raw, KIND_LOGS)?;
        let addrs = match req.filter.get("address") {
            Some(v) => Some(parse_addresses(v)?),
            None => None,
        };
        let topics = match req.filter.get("topics") {
            Some(v) => parse_topics(v)?,
            None => Vec::new(),
        };
        let (from_ref, to_ref) = self.resolve_range(&req)?;
        let (from, to) = (from_ref.number, to_ref.number);
        let mut touched = HashMap::new();
        let (lo, hi) = if req.desc { (to, from) } else { (from, to) };
        let limit = limit_for(&req);
        let sel = req.fields.get("logs").and_then(Option::as_ref);
        self.check_history_range(lo, hi, true, true, false).await?;

        let addr_raw: Option<Vec<[u8; 20]>> =
            addrs.as_ref().map(|v| v.iter().map(|a| *a.as_ref()).collect());
        let topics_raw: Vec<Option<Vec<[u8; 32]>>> = topics
            .iter()
            .map(|e| e.as_ref().map(|ts| ts.iter().map(|t| t.0).collect()))
            .collect();
        let plan = |flags: u32, _all_traced: bool| {
            build_log_clauses(flags, addr_raw.as_deref(), &topics_raw)
        };

        let match_log = |lg: &Value| -> bool {
            if let Some(ref as_) = addrs {
                let a = lg.get("address").and_then(Value::as_str).and_then(|s| s.parse::<Address>().ok());
                if a.is_none_or(|x| !as_.contains(&x)) {
                    return false;
                }
            }
            if !topics.is_empty() {
                let lts = lg.get("topics").and_then(Value::as_array);
                if lts.map_or(0, Vec::len) < topics.len() {
                    return false;
                }
                for (pos, want) in topics.iter().enumerate() {
                    let Some(ws) = want else { continue };
                    let got = lts
                        .and_then(|arr| arr.get(pos))
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<B256>().ok());
                    if got.is_none_or(|x| !ws.contains(&x)) {
                        return false;
                    }
                }
            }
            true
        };

        let mut items = Vec::new();
        let mut ref_blocks = Vec::new();
        let mut ref_txs = Vec::new();
        let mut cursor = to;

        let scan_block = async |bn: u64, tx_sub: Option<&HashSet<u32>>| -> RpcResult<(Option<B256>, Vec<(Value, u32)>)> {
            let blk = self
                .load_rpc_block_json(bn, false)
                .await?
                .ok_or_else(|| unavail(format!("block {bn} unavailable")))?;
            let bh = parse_block_hash_field(&blk, bn)?;
            let tx_cnt = blk
                .get("transactions")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            if tx_cnt == 0 {
                if tx_sub.is_some_and(|s| !s.is_empty()) {
                    return Err(unavail("query range changed during execution"));
                }
                return Ok((Some(bh), Vec::new()));
            }
            let rcs = self.require_rpc_receipts(bn, bh, tx_cnt).await?;
            if let Some(rc_bh) = rcs.first().and_then(|r| parse_block_hash_field_opt(r))
                && rc_bh != bh
            {
                return Err(unavail("query range changed during execution"));
            }
            if tx_sub.is_some_and(|s| s.iter().any(|&ti| (ti as usize) >= rcs.len())) {
                return Err(unavail("query range changed during execution"));
            }
            let mut out = Vec::new();
            for (ti, rc) in rcs.iter().enumerate() {
                if tx_sub.is_some_and(|s| !s.contains(&(ti as u32))) {
                    continue;
                }
                if let Some(lgs) = rc.get("logs").and_then(Value::as_array) {
                    for lg in lgs {
                        if match_log(lg) {
                            let obj = lg.as_object().cloned().unwrap_or_default();
                            out.push((project_obj(obj, sel), ti as u32));
                        }
                    }
                }
            }
            if req.desc {
                out.reverse();
            }
            Ok((Some(bh), out))
        };

        if let Some((mut cands, mut last_blk, mut has_more)) =
            self.query_candidates_batch_plan_checked(plan, lo, hi, req.desc, false, 64)
        {
            let (mut cur_lo, mut cur_hi) = (lo, hi);
            loop {
                let mut i = 0usize;
                while i < cands.len() {
                    let bn = cands[i].block_num;
                    let mut sub = HashSet::new();
                    while i < cands.len() && cands[i].block_num == bn {
                        sub.insert(cands[i].tx_index);
                        i += 1;
                    }
                    let (bh, matched) = scan_block(bn, Some(&sub)).await?;
                    if let Some(h) = bh {
                        record_block_hash(&mut touched, bn, h)?;
                    }
                    for (v, ti) in matched {
                        items.push(v);
                        ref_blocks.push(bn);
                        ref_txs.push(BlockTx { block_num: bn, tx_index: ti });
                    }
                    cursor = bn;
                    if items.len() >= limit {
                        break;
                    }
                }
                if items.len() >= limit {
                    break;
                }
                if !has_more {
                    cursor = to;
                    break;
                }
                if req.desc {
                    cur_hi = last_blk - 1;
                } else {
                    cur_lo = last_blk + 1;
                }
                let Some(next_batch) =
                    self.query_candidates_batch_plan_checked(plan, cur_lo, cur_hi, req.desc, false, 64)
                else {
                    return Err(unavail("query range changed during execution"));
                };
                (cands, last_blk, has_more) = next_batch;
            }
        } else {
            let mut cur = from;
            loop {
                let (bh, matched) = scan_block(cur, None).await?;
                if let Some(h) = bh {
                    record_block_hash(&mut touched, cur, h)?;
                }
                for (v, ti) in matched {
                    items.push(v);
                    ref_blocks.push(cur);
                    ref_txs.push(BlockTx { block_num: cur, tx_index: ti });
                }
                cursor = cur;
                if items.len() >= limit || cur == to {
                    break;
                }
                cur = if req.desc { cur - 1 } else { cur + 1 };
            }
        }

        self.finish_response("logs", items, &req, from_ref, to_ref, cursor, ref_blocks, ref_txs, touched).await
    }

    async fn query_traces(&self, raw: Value) -> RpcResult<Value> {
        self.query_frames_impl(raw, KIND_TRACES, false).await
    }

    async fn query_transfers(&self, raw: Value) -> RpcResult<Value> {
        self.query_frames_impl(raw, KIND_TRANSFERS, true).await
    }
}

// --- Extraction & Formatting Helpers ---

#[derive(Clone, Copy)]
struct BlockRef {
    number: u64,
    hash: B256,
    parent_hash: B256,
}

impl BlockRef {
    fn to_json(self) -> Value {
        json!({
            "number": format!("0x{:x}", self.number),
            "hash": format!("{:#x}", self.hash),
            "parentHash": format!("{:#x}", self.parent_hash),
        })
    }
}

fn record_block_hash(touched: &mut HashMap<u64, B256>, bn: u64, h: B256) -> RpcResult<()> {
    if let Some(&prev) = touched.get(&bn)
        && prev != h
    {
        return Err(unavail("query range changed during execution"));
    }
    touched.insert(bn, h);
    Ok(())
}

fn needs_receipt_fields(req: &QueryRequest) -> bool {
    let Some(sel) = req.fields.get("transactions") else {
        return false;
    };
    let Some(keep) = sel else {
        return true;
    };
    const RECEIPT_FIELDS: &[&str] = &[
        "status",
        "root",
        "cumulativeGasUsed",
        "gasUsed",
        "effectiveGasPrice",
        "contractAddress",
        "logsBloom",
        "blobGasUsed",
        "blobGasPrice",
    ];
    RECEIPT_FIELDS.iter().any(|&f| keep.contains(f))
}

fn parse_block_hash_field_opt(obj: &Value) -> Option<B256> {
    obj.get("blockHash")
        .or_else(|| obj.get("hash"))
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<B256>().ok())
}

fn parse_block_hash_field(obj: &Value, bn: u64) -> RpcResult<B256> {
    parse_block_hash_field_opt(obj).ok_or_else(|| unavail(format!("block {bn} hash unavailable")))
}

fn extract_block_postings(
    block_num: u64,
    block_hash: B256,
    parent_hash: B256,
    miner: [u8; 20],
    timestamp: u64,
    traced: bool,
    txs: &[Value],
    receipts: &[Value],
    traces: &[(LocalizedTransactionTrace, u64, Vec<u8>)],
) -> BlockEvent {
    let mut postings = Vec::<(u64, u32)>::new();
    for (i, tx) in txs.iter().enumerate() {
        let ti = i as u32;
        let from = tx.get("from").and_then(Value::as_str).and_then(|s| s.parse::<Address>().ok());
        if let Some(f) = from {
            postings.push((hash_tag_addr(TAG_TX_FROM, f.as_ref()), ti));
        }
        let rc = receipts.get(i);
        let to_addr = tx
            .get("to")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<Address>().ok());
        let created = rc
            .and_then(|r| r.get("contractAddress"))
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<Address>().ok());
        if let Some(t) = to_addr {
            postings.push((hash_tag_addr(TAG_TX_TO, t.as_ref()), ti));
            if let Some(inp) = tx.get("input").and_then(Value::as_str)
                && let Some(h) = inp.strip_prefix("0x")
                && h.len() >= 8
                && let Ok(b) = hex::decode(&h[..8])
            {
                let sel: [u8; 4] = b.try_into().unwrap();
                postings.push((hash_tag_addr_sel(TAG_TX_TO_SEL, t.as_ref(), &sel), ti));
            }
        } else if let Some(c) = created {
            postings.push((hash_tag_addr(TAG_TX_TO, c.as_ref()), ti));
        }
        let val = tx
            .get("value")
            .and_then(Value::as_str)
            .and_then(|s| s.parse::<U256>().ok())
            .unwrap_or(U256::ZERO);
        let status_ok = rc
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str)
            .is_none_or(|s| s == "0x1");
        if !val.is_zero() && status_ok {
            if let Some(f) = from {
                postings.push((hash_tag_addr(TAG_TX_ETH_OUT, f.as_ref()), ti));
            }
            if let Some(t) = to_addr.or(created) {
                postings.push((hash_tag_addr(TAG_TX_ETH_IN, t.as_ref()), ti));
            }
        }
        if let Some(lgs) = rc.and_then(|r| r.get("logs")).and_then(Value::as_array) {
            for lg in lgs {
                let Some(addr) =
                    lg.get("address").and_then(Value::as_str).and_then(|s| s.parse::<Address>().ok())
                else {
                    continue;
                };
                postings.push((hash_tag_addr(TAG_LOG_ADDR, addr.as_ref()), ti));
                let topics: Vec<B256> = lg
                    .get("topics")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().and_then(|s| s.parse::<B256>().ok()))
                            .collect()
                    })
                    .unwrap_or_default();
                for (tp, topic) in topics.iter().take(4).enumerate() {
                    postings.push((hash_tag_topic(tp, topic.as_ref()), ti));
                }
                if !topics.is_empty() {
                    postings.push((hash_tag_addr_t0(addr.as_ref(), topics[0].as_ref()), ti));
                    if topics.len() >= 2 {
                        postings.push((
                            hash_tag_t0_ti(TAG_LOG_T0_T1, topics[0].as_ref(), topics[1].as_ref()),
                            ti,
                        ));
                    }
                    if topics.len() >= 3 {
                        postings.push((
                            hash_tag_t0_ti(TAG_LOG_T0_T2, topics[0].as_ref(), topics[2].as_ref()),
                            ti,
                        ));
                    }
                }
            }
        }
    }

    for (tr, _, _) in traces {
        let Some(ti_u64) = tr.transaction_position else { continue };
        let ti = ti_u64 as u32;
        let (from, to, val, input, is_delegate) = match &tr.trace.action {
            Action::Call(c) => {
                let is_del = matches!(
                    c.call_type,
                    alloy_rpc_types_trace::parity::CallType::DelegateCall
                        | alloy_rpc_types_trace::parity::CallType::CallCode
                );
                (c.from, Some(c.to), c.value, c.input.as_ref(), is_del)
            }
            Action::Create(c) => {
                let created = match &tr.trace.result {
                    Some(TraceOutput::Create(cr)) => Some(cr.address),
                    _ => None,
                };
                (c.from, created, c.value, c.init.as_ref(), false)
            }
            Action::Selfdestruct(s) => (s.address, Some(s.refund_address), s.balance, &[][..], false),
            Action::Reward(_) => continue,
        };
        postings.push((hash_tag_addr(TAG_TRACE_FROM, from.as_ref()), ti));
        if let Some(t) = to {
            postings.push((hash_tag_addr(TAG_TRACE_TO, t.as_ref()), ti));
            if input.len() >= 4 {
                let sel: [u8; 4] = input[0..4].try_into().unwrap();
                postings.push((hash_tag_addr_sel(TAG_TRACE_TO_SEL, t.as_ref(), &sel), ti));
            }
        }
        if !val.is_zero() && !is_delegate {
            postings.push((hash_tag_addr(TAG_ETH_OUT, from.as_ref()), ti));
            if let Some(t) = to {
                postings.push((hash_tag_addr(TAG_ETH_IN, t.as_ref()), ti));
            }
            if !tr.trace.trace_address.is_empty() {
                postings.push((hash_tag_addr(TAG_INT_ETH_OUT, from.as_ref()), ti));
                if let Some(t) = to {
                    postings.push((hash_tag_addr(TAG_INT_ETH_IN, t.as_ref()), ti));
                }
            }
        }
    }

    BlockEvent {
        block_num,
        block_hash: block_hash.0,
        parent_hash: parent_hash.0,
        miner,
        timestamp,
        traced,
        tx_count: txs.len() as u32,
        postings,
    }
}

fn merge_tx_and_receipt(tx: &Value, rc: Option<&Value>, sel: Option<&HashSet<String>>) -> Value {
    let mut obj = tx.as_object().cloned().unwrap_or_default();
    if let Some(Value::Object(rm)) = rc {
        for (k, v) in rm {
            if k == "logs" || k == "transactionHash" {
                continue;
            }
            obj.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
    project_obj(obj, sel)
}

fn project_obj(mut obj: Map<String, Value>, sel: Option<&HashSet<String>>) -> Value {
    if let Some(keep) = sel {
        obj.retain(|k, _| keep.contains(k));
    }
    Value::Object(obj)
}

struct FlatFrame {
    typ: String,
    from: Address,
    to: Option<Address>,
    value: U256,
    gas: u64,
    gas_used: u64,
    input: Vec<u8>,
    output: Vec<u8>,
    error: Option<String>,
    reverted: bool,
    block_hash: B256,
    block_number: u64,
    tx_hash: B256,
    tx_index: u64,
    trace_address: Vec<usize>,
}

impl FlatFrame {
    fn to_json(&self, sel: Option<&HashSet<String>>) -> Value {
        let mut obj = Map::new();
        obj.insert("type".into(), Value::String(self.typ.clone()));
        obj.insert("from".into(), Value::String(format!("{:#x}", self.from)));
        obj.insert(
            "to".into(),
            match self.to {
                Some(a) => Value::String(format!("{a:#x}")),
                None => Value::Null,
            },
        );
        obj.insert("value".into(), Value::String(format!("0x{:x}", self.value)));
        obj.insert("gas".into(), Value::String(format!("0x{:x}", self.gas)));
        obj.insert("gasUsed".into(), Value::String(format!("0x{:x}", self.gas_used)));
        obj.insert("input".into(), Value::String(format!("0x{}", hex::encode(&self.input))));
        obj.insert("output".into(), Value::String(format!("0x{}", hex::encode(&self.output))));
        obj.insert(
            "error".into(),
            match &self.error {
                Some(e) => Value::String(e.clone()),
                None => Value::Null,
            },
        );
        obj.insert("reverted".into(), Value::Bool(self.reverted));
        obj.insert("blockHash".into(), Value::String(format!("{:#x}", self.block_hash)));
        obj.insert("blockNumber".into(), Value::String(format!("0x{:x}", self.block_number)));
        obj.insert("transactionHash".into(), Value::String(format!("{:#x}", self.tx_hash)));
        obj.insert("transactionIndex".into(), Value::String(format!("0x{:x}", self.tx_index)));
        obj.insert(
            "traceAddress".into(),
            Value::Array(self.trace_address.iter().map(|&n| Value::from(n as u64)).collect()),
        );
        project_obj(obj, sel)
    }
}

fn build_mip16_traces(
    nodes: &[CallTraceNode],
    info: TransactionInfo,
) -> Vec<(LocalizedTransactionTrace, u64, Vec<u8>)> {
    fn walk(
        nodes: &[CallTraceNode],
        idx: usize,
        path: &mut Vec<usize>,
        info: TransactionInfo,
        out: &mut Vec<(LocalizedTransactionTrace, u64, Vec<u8>)>,
    ) {
        let Some(node) = nodes.get(idx) else { return };
        let mut trace = node.parity_transaction_trace(path.clone());
        let sd = if node.is_selfdestruct() {
            let mut sd_addr = path.clone();
            sd_addr.push(trace.subtraces);
            let child = node.parity_selfdestruct_trace(sd_addr);
            if child.is_some() {
                trace.subtraces += 1;
            }
            child
        } else {
            None
        };
        out.push((
            LocalizedTransactionTrace {
                trace,
                transaction_position: info.index,
                transaction_hash: info.hash,
                block_number: info.block_number,
                block_hash: info.block_hash,
            },
            node.trace.gas_used,
            node.trace.output.to_vec(),
        ));
        for (ci, &child_idx) in node.children.iter().enumerate() {
            path.push(ci);
            walk(nodes, child_idx, path, info, out);
            path.pop();
        }
        if let Some(sd_trace) = sd {
            out.push((
                LocalizedTransactionTrace {
                    trace: sd_trace,
                    transaction_position: info.index,
                    transaction_hash: info.hash,
                    block_number: info.block_number,
                    block_hash: info.block_hash,
                },
                0,
                Vec::new(),
            ));
        }
    }
    let mut out = Vec::with_capacity(nodes.len());
    if !nodes.is_empty() {
        let mut path = Vec::new();
        walk(nodes, 0, &mut path, info, &mut out);
    }
    out
}

fn convert_parity_traces(
    traces: &[(LocalizedTransactionTrace, u64, Vec<u8>)],
    include_reverted: bool,
) -> Vec<FlatFrame> {
    let mut out = Vec::new();
    let mut cur_tx = u64::MAX;
    let mut rev_depth: Option<usize> = None;
    for (tr, raw_gas_used, raw_output) in traces {
        let (Some(ti), Some(tx_hash), Some(bh), Some(bn)) = (
            tr.transaction_position,
            tr.transaction_hash,
            tr.block_hash,
            tr.block_number,
        ) else {
            continue;
        };
        if ti != cur_tx {
            cur_tx = ti;
            rev_depth = None;
        }
        if rev_depth.is_some_and(|d| tr.trace.trace_address.len() <= d) {
            rev_depth = None;
        }
        let has_err = tr.trace.error.is_some();
        let reverted = rev_depth.is_some() || has_err;
        if rev_depth.is_none() && has_err {
            rev_depth = Some(tr.trace.trace_address.len());
        }
        if reverted && !include_reverted {
            continue;
        }
        let (typ, from, mut to, value, gas, input) = match &tr.trace.action {
            Action::Call(c) => {
                let ct = match c.call_type {
                    alloy_rpc_types_trace::parity::CallType::Call => "CALL",
                    alloy_rpc_types_trace::parity::CallType::CallCode => "CALLCODE",
                    alloy_rpc_types_trace::parity::CallType::DelegateCall => "DELEGATECALL",
                    alloy_rpc_types_trace::parity::CallType::StaticCall => "STATICCALL",
                    _ => "CALL",
                };
                (ct.to_string(), c.from, Some(c.to), c.value, c.gas, c.input.to_vec())
            }
            Action::Create(c) => {
                let ct = match c.creation_method {
                    alloy_rpc_types_trace::parity::CreationMethod::Create2 => "CREATE2",
                    _ => "CREATE",
                };
                (ct.to_string(), c.from, None, c.value, c.gas, c.init.to_vec())
            }
            Action::Selfdestruct(s) => (
                "SELFDESTRUCT".to_string(),
                s.address,
                Some(s.refund_address),
                s.balance,
                0u64,
                Vec::new(),
            ),
            Action::Reward(_) => continue,
        };
        let (gas_used, output) = match &tr.trace.result {
            Some(TraceOutput::Call(r)) => (r.gas_used, r.output.to_vec()),
            Some(TraceOutput::Create(r)) => {
                to = Some(r.address);
                (r.gas_used, r.code.to_vec())
            }
            None => (*raw_gas_used, raw_output.clone()),
        };
        out.push(FlatFrame {
            typ,
            from,
            to,
            value,
            gas,
            gas_used,
            input,
            output,
            error: tr.trace.error.clone(),
            reverted,
            block_hash: bh,
            block_number: bn,
            tx_hash,
            tx_index: ti,
            trace_address: tr.trace.trace_address.clone(),
        });
    }
    out
}

// --- Normative MIP-16 Request Validation ---

#[derive(Clone, Copy)]
struct QueryKind {
    primary: &'static str,
    relations: &'static [&'static str],
    filters: &'static [&'static str],
}

const KIND_BLOCKS: QueryKind = QueryKind { primary: "blocks", relations: &[], filters: &["miner"] };
const KIND_TRANSACTIONS: QueryKind = QueryKind {
    primary: "transactions",
    relations: &["blocks"],
    filters: &["from", "to", "selector"],
};
const KIND_LOGS: QueryKind = QueryKind {
    primary: "logs",
    relations: &["blocks", "transactions"],
    filters: &["address", "topics"],
};
const KIND_TRACES: QueryKind = QueryKind {
    primary: "traces",
    relations: &["blocks", "transactions"],
    filters: &["from", "to", "selector", "includeReverted"],
};
const KIND_TRANSFERS: QueryKind = QueryKind {
    primary: "transfers",
    relations: &["blocks", "transactions"],
    filters: &["from", "to", "includeReverted"],
};

fn is_allowed_field(typ: &str, name: &str) -> bool {
    match typ {
        "blocks" => matches!(
            name,
            "number"
                | "hash"
                | "parentHash"
                | "nonce"
                | "sha3Uncles"
                | "logsBloom"
                | "transactionsRoot"
                | "stateRoot"
                | "receiptsRoot"
                | "miner"
                | "difficulty"
                | "totalDifficulty"
                | "extraData"
                | "size"
                | "gasLimit"
                | "gasUsed"
                | "timestamp"
                | "mixHash"
                | "baseFeePerGas"
                | "withdrawalsRoot"
                | "blobGasUsed"
                | "excessBlobGas"
                | "parentBeaconBlockRoot"
                | "requestsHash"
        ),
        "transactions" => matches!(
            name,
            "hash"
                | "blockHash"
                | "blockNumber"
                | "blockTimestamp"
                | "transactionIndex"
                | "from"
                | "to"
                | "value"
                | "gas"
                | "gasPrice"
                | "maxFeePerGas"
                | "maxPriorityFeePerGas"
                | "maxFeePerBlobGas"
                | "input"
                | "nonce"
                | "type"
                | "accessList"
                | "chainId"
                | "blobVersionedHashes"
                | "authorizationList"
                | "v"
                | "r"
                | "s"
                | "yParity"
                | "status"
                | "root"
                | "cumulativeGasUsed"
                | "gasUsed"
                | "effectiveGasPrice"
                | "contractAddress"
                | "logsBloom"
                | "blobGasUsed"
                | "blobGasPrice"
        ),
        "logs" => matches!(
            name,
            "address"
                | "topics"
                | "data"
                | "blockNumber"
                | "blockHash"
                | "blockTimestamp"
                | "transactionHash"
                | "transactionIndex"
                | "logIndex"
                | "removed"
        ),
        "traces" | "transfers" => matches!(
            name,
            "type"
                | "from"
                | "to"
                | "value"
                | "gas"
                | "gasUsed"
                | "input"
                | "output"
                | "error"
                | "reverted"
                | "blockHash"
                | "blockNumber"
                | "transactionHash"
                | "transactionIndex"
                | "traceAddress"
        ),
        _ => false,
    }
}

#[derive(Clone, Copy)]
enum BlockBound {
    Number(u64),
    Earliest,
    Latest,
    Safe,
    Finalized,
}

struct QueryRequest {
    from: Option<BlockBound>,
    to: Option<BlockBound>,
    desc: bool,
    target: Option<u64>,
    filter: Map<String, Value>,
    fields: HashMap<String, Option<HashSet<String>>>,
}

fn limit_for(req: &QueryRequest) -> usize {
    req.target.map(|t| t.min(DEFAULT_MAX_OBJECTS as u64) as usize).unwrap_or(DEFAULT_MAX_OBJECTS)
}

fn decode_hex_u64(s: &str) -> RpcResult<u64> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv(format!("invalid hex quantity {s:?}")))?;
    if h.starts_with('+') || (h.len() > 1 && h.starts_with('0')) {
        return Err(inv(format!("invalid hex quantity {s:?}")));
    }
    u64::from_str_radix(h, 16).map_err(|_| inv(format!("invalid hex quantity {s:?}")))
}

fn parse_bound(v: &Value, key: &str) -> RpcResult<BlockBound> {
    let s = v.as_str().ok_or_else(|| inv(format!("invalid {key}")))?;
    match s {
        "earliest" => Ok(BlockBound::Earliest),
        "latest" => Ok(BlockBound::Latest),
        "safe" => Ok(BlockBound::Safe),
        "finalized" => Ok(BlockBound::Finalized),
        _ => Ok(BlockBound::Number(decode_hex_u64(s)?)),
    }
}

fn non_empty_filter_val(v: &Value) -> bool {
    if v.is_null() {
        return false;
    }
    if let Some(arr) = v.as_array() {
        return !arr.is_empty() && !arr.iter().any(Value::is_null);
    }
    true
}

fn parse_request(val: &Value, k: QueryKind) -> RpcResult<QueryRequest> {
    let obj = val.as_object().ok_or_else(|| inv("request must be an object"))?;
    let mut req = QueryRequest {
        from: None,
        to: None,
        desc: false,
        target: None,
        filter: Map::new(),
        fields: HashMap::from([(k.primary.to_string(), None)]),
    };
    for (key, v) in obj {
        match key.as_str() {
            "fromBlock" => req.from = Some(parse_bound(v, "fromBlock")?),
            "toBlock" => req.to = Some(parse_bound(v, "toBlock")?),
            "target" => {
                let s = v.as_str().ok_or_else(|| inv("invalid target"))?;
                let n = decode_hex_u64(s)?;
                if n == 0 {
                    return Err(inv("target must be > 0"));
                }
                req.target = Some(n);
            }
            "order" => match v.as_str() {
                Some("asc") => req.desc = false,
                Some("desc") => req.desc = true,
                _ => return Err(inv("order must be asc or desc")),
            },
            "filter" => {
                let fm = v.as_object().ok_or_else(|| inv("filter must be an object"))?;
                for (fname, fval) in fm {
                    if !k.filters.contains(&fname.as_str()) {
                        return Err(inv(format!("unknown filter {fname:?}")));
                    }
                    if fname != "topics" && !non_empty_filter_val(fval) {
                        return Err(inv(format!("filter {fname:?} must be non-null/non-empty")));
                    }
                }
                req.filter = fm.clone();
            }
            "fields" => {
                let sm = v.as_object().ok_or_else(|| inv("fields must be an object"))?;
                if !sm.contains_key(k.primary) {
                    return Err(inv(format!("fields must select {}", k.primary)));
                }
                let mut fields = HashMap::new();
                for (typ, fval) in sm {
                    if typ != k.primary && !k.relations.contains(&typ.as_str()) {
                        return Err(inv(format!("unsupported relation {typ:?}")));
                    }
                    if fval.as_str() == Some("all") {
                        fields.insert(typ.clone(), None);
                    } else if let Some(arr) = fval.as_array() {
                        if arr.is_empty() {
                            return Err(inv(format!("fields.{typ} must be non-empty")));
                        }
                        let mut set = HashSet::with_capacity(arr.len());
                        for item in arr {
                            let fname =
                                item.as_str().ok_or_else(|| inv("field names must be strings"))?;
                            if !is_allowed_field(typ, fname) {
                                return Err(inv(format!("unsupported {typ} field {fname:?}")));
                            }
                            set.insert(fname.to_string());
                        }
                        fields.insert(typ.clone(), Some(set));
                    } else {
                        return Err(inv(format!("fields.{typ} must be \"all\" or non-empty array")));
                    }
                }
                req.fields = fields;
            }
            _ => return Err(inv(format!("unknown request key {key:?}"))),
        }
    }
    Ok(req)
}

fn parse_addr_hex(s: &str) -> RpcResult<Address> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv("invalid address"))?;
    if h.len() != 40 {
        return Err(inv(format!("invalid address {s:?}")));
    }
    let b = hex::decode(h).map_err(|_| inv(format!("invalid address {s:?}")))?;
    Ok(Address::from_slice(&b))
}

fn parse_addresses(v: &Value) -> RpcResult<Vec<Address>> {
    if let Some(s) = v.as_str() {
        return Ok(vec![parse_addr_hex(s)?]);
    }
    let arr = v.as_array().ok_or_else(|| inv("invalid address filter"))?;
    if arr.is_empty() {
        return Err(inv("empty address filter"));
    }
    arr.iter().map(|item| parse_addr_hex(item.as_str().ok_or_else(|| inv("invalid address"))?)).collect()
}

fn parse_sel_hex(s: &str) -> RpcResult<[u8; 4]> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv("invalid selector"))?;
    if h.len() != 8 {
        return Err(inv(format!("invalid selector {s:?}")));
    }
    let b = hex::decode(h).map_err(|_| inv(format!("invalid selector {s:?}")))?;
    Ok(b.try_into().unwrap())
}

fn parse_selectors(v: &Value) -> RpcResult<Vec<[u8; 4]>> {
    if let Some(s) = v.as_str() {
        return Ok(vec![parse_sel_hex(s)?]);
    }
    let arr = v.as_array().ok_or_else(|| inv("invalid selector filter"))?;
    if arr.is_empty() {
        return Err(inv("empty selector filter"));
    }
    arr.iter()
        .map(|item| parse_sel_hex(item.as_str().ok_or_else(|| inv("invalid selector"))?))
        .collect()
}

fn parse_hash_hex(s: &str) -> RpcResult<B256> {
    let h = s.strip_prefix("0x").ok_or_else(|| inv("invalid topic"))?;
    if h.len() != 64 {
        return Err(inv(format!("invalid topic {s:?}")));
    }
    let b = hex::decode(h).map_err(|_| inv(format!("invalid topic {s:?}")))?;
    Ok(B256::from_slice(&b))
}

fn parse_topics(v: &Value) -> RpcResult<Vec<Option<Vec<B256>>>> {
    let arr = v.as_array().ok_or_else(|| inv("topics must be an array of 1..4 entries"))?;
    if arr.is_empty() || arr.len() > 4 {
        return Err(inv("topics must have 1..4 entries"));
    }
    let mut out = Vec::with_capacity(arr.len());
    for entry in arr {
        if entry.is_null() {
            out.push(None);
        } else if let Some(s) = entry.as_str() {
            out.push(Some(vec![parse_hash_hex(s)?]));
        } else if let Some(sub) = entry.as_array() {
            if sub.is_empty() {
                return Err(inv("topics entry array must be non-empty"));
            }
            let mut hs = Vec::with_capacity(sub.len());
            for item in sub {
                let s = item.as_str().ok_or_else(|| inv("topics entry must contain only hashes"))?;
                hs.push(parse_hash_hex(s)?);
            }
            out.push(Some(hs));
        } else {
            return Err(inv("invalid topics entry"));
        }
    }
    Ok(out)
}

fn extract_trace_block_result<T>(
    n: u64,
    traces: Option<Vec<Vec<T>>>,
) -> RpcResult<Vec<T>> {
    let Some(v) = traces else {
        return Err(unavail(format!("traces unavailable for block {n}")));
    };
    Ok(v.into_iter().flatten().collect())
}

fn validate_receipts_block_hash(expected: B256, receipts: &[Value]) -> RpcResult<()> {
    for rc in receipts {
        match parse_block_hash_field_opt(rc) {
            Some(h) if h == expected => {}
            _ => return Err(unavail("receipt blockHash mismatch during reorg")),
        }
    }
    Ok(())
}

fn validate_traces_block_hash(
    expected: B256,
    traces: &[(LocalizedTransactionTrace, u64, Vec<u8>)],
) -> RpcResult<()> {
    for (tr, _, _) in traces {
        if tr.block_hash != Some(expected) {
            return Err(unavail("trace blockHash mismatch during reorg"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod trace_result_tests {
    use super::*;
    use evm2::interpreter::InstrStop;
    use evm2_inspectors::tracing::types::{CallKind, CallTrace};

    #[test]
    fn quantity_syntax_and_range() {
        for (raw, expected) in [("0x0", 0), ("0xaF", 175), ("0xffffffffffffffff", u64::MAX)] {
            assert_eq!(decode_hex_u64(raw).ok(), Some(expected));
        }
        for raw in ["0x+1", "0x01", "0x", "0x10000000000000000", "1"] {
            assert!(decode_hex_u64(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn unavailable_trace_block_none_returns_error_not_empty() {
        let err = extract_trace_block_result::<(LocalizedTransactionTrace, u64, Vec<u8>)>(42, None).unwrap_err();
        assert_eq!(err.code(), -32001);
        let empty = extract_trace_block_result::<(LocalizedTransactionTrace, u64, Vec<u8>)>(42, Some(Vec::new())).unwrap();
        assert!(empty.is_empty());
    }

    #[test]
    fn precompile_inclusion_and_halt_gas_used() {
        let info = TransactionInfo {
            hash: Some(B256::repeat_byte(0x11)),
            index: Some(0),
            block_hash: Some(B256::repeat_byte(0x22)),
            block_number: Some(9),
            ..Default::default()
        };
        let mut root = CallTraceNode {
            idx: 0,
            children: vec![1, 2],
            trace: CallTrace {
                depth: 0,
                success: true,
                kind: CallKind::Call,
                caller: Address::repeat_byte(0xaa),
                address: Address::repeat_byte(0xbb),
                gas_limit: 100_000,
                gas_used: 30_000,
                ..Default::default()
            },
            ..Default::default()
        };
        root.trace.status = Some(InstrStop::Return);
        let precompile_child = CallTraceNode {
            parent: Some(0),
            idx: 1,
            trace: CallTrace {
                depth: 1,
                success: true,
                status: Some(InstrStop::Return),
                kind: CallKind::StaticCall,
                caller: Address::repeat_byte(0xbb),
                address: Address::with_last_byte(0x04),
                value: U256::ZERO,
                gas_limit: 50_000,
                gas_used: 15,
                maybe_precompile: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let halted_sibling = CallTraceNode {
            parent: Some(0),
            idx: 2,
            trace: CallTrace {
                depth: 1,
                success: false,
                status: Some(InstrStop::InvalidFEOpcode),
                kind: CallKind::Call,
                caller: Address::repeat_byte(0xbb),
                address: Address::repeat_byte(0xcc),
                gas_limit: 40_000,
                gas_used: 40_000,
                ..Default::default()
            },
            ..Default::default()
        };
        let traces = build_mip16_traces(&[root, precompile_child, halted_sibling], info);
        assert_eq!(traces.len(), 3);
        let frames = convert_parity_traces(&traces, true);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[1].to, Some(Address::with_last_byte(0x04)));
        assert_eq!(frames[1].trace_address, vec![0]);
        assert_eq!(frames[2].trace_address, vec![1]);
        assert_eq!(frames[2].gas_used, 40_000);
        assert!(frames[2].reverted);
    }

    #[test]
    fn receipt_and_trace_block_hash_validation_rejects_fork_mix() {
        let hash_a = B256::repeat_byte(0xaa);
        let hash_b = B256::repeat_byte(0xbb);

        let ok_rc = vec![serde_json::json!({ "blockHash": format!("{hash_a:#x}") })];
        assert!(validate_receipts_block_hash(hash_a, &ok_rc).is_ok());

        let bad_rc = vec![serde_json::json!({ "blockHash": format!("{hash_b:#x}") })];
        assert!(validate_receipts_block_hash(hash_a, &bad_rc).is_err());

        let missing_rc = vec![serde_json::json!({})];
        assert!(validate_receipts_block_hash(hash_a, &missing_rc).is_err());

        let (mut tr, _, _) = build_mip16_traces(
            &[CallTraceNode::default()],
            TransactionInfo {
                block_hash: Some(hash_a),
                block_number: Some(1),
                index: Some(0),
                ..Default::default()
            },
        )
        .pop()
        .unwrap();
        assert!(validate_traces_block_hash(hash_a, &[(tr.clone(), 0, Vec::new())]).is_ok());

        tr.block_hash = Some(hash_b);
        assert!(validate_traces_block_hash(hash_a, &[(tr.clone(), 0, Vec::new())]).is_err());

        tr.block_hash = None;
        assert!(validate_traces_block_hash(hash_a, &[(tr, 0, Vec::new())]).is_err());
    }

    #[tokio::test]
    async fn rpc_fault_matrix_pruned_startup_earliest_and_indexed_availability() {
        use alloy_consensus::{Header, TxLegacy};
        use alloy_primitives::{bytes, Log, Signature, TxKind};
        use reth_chainspec::ChainSpecProvider;
        use reth_ethereum_primitives::{Block, BlockBody, Transaction, TransactionSigned};
        use reth_evm_ethereum::EthEvmConfig;
        use reth_network_api::noop::NoopNetwork;
        use reth_provider::test_utils::MockEthProvider;
        use reth_transaction_pool::test_utils::testing_pool;
        use std::sync::atomic::{AtomicU64, Ordering};

        use crate::EthApiBuilder;

        static CNT: AtomicU64 = AtomicU64::new(0);
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
            "target/test_reth_mip16_rpc_fault_{}_{}",
            std::process::id(),
            CNT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let to_addr = Address::repeat_byte(0x22);
        let log_addr = Address::repeat_byte(0x33);
        let topic0 = B256::repeat_byte(0x44);

        let mk_signed_tx = |nonce: u64| -> TransactionSigned {
            let tx = TxLegacy {
                chain_id: Some(1),
                nonce,
                gas_price: 1_000_000_000,
                gas_limit: 21_000,
                to: TxKind::Call(to_addr),
                value: U256::from(100),
                input: bytes!("a9059cbb00000000"),
            };
            // Deterministic valid secp256k1 signature (r=1, s=1, y_parity=false) recovers a real sender.
            let sig = Signature::new(U256::from(1), U256::from(1), false);
            TransactionSigned::new_unhashed(Transaction::Legacy(tx), sig)
        };
        let mk_receipt = || -> reth_ethereum_primitives::Receipt {
            reth_ethereum_primitives::Receipt {
                tx_type: reth_ethereum_primitives::TxType::Legacy,
                success: true,
                cumulative_gas_used: 21_000,
                logs: vec![Log::new_unchecked(log_addr, vec![topic0], bytes!("deadbeef"))],
            }
        };

        let build_provider = |prune_below: u64, omit_receipts_at: Option<u64>| -> MockEthProvider {
            let provider = MockEthProvider::default();
            let mut prev_hash = B256::ZERO;
            for n in 0..=5u64 {
                let header = Header {
                    number: n,
                    parent_hash: prev_hash,
                    gas_limit: 30_000_000,
                    timestamp: 1_700_000_000 + n * 12,
                    ..Default::default()
                };
                let bh = header.hash_slow();
                if n == 0 {
                    provider.add_block(bh, Block { header, body: BlockBody::default() });
                } else if n < prune_below {
                    // Header exists, body & receipts are pruned.
                    provider.add_header(bh, header);
                } else {
                    let tx = mk_signed_tx(n);
                    provider.add_block(
                        bh,
                        Block {
                            header,
                            body: BlockBody { transactions: vec![tx], ..Default::default() },
                        },
                    );
                    if omit_receipts_at != Some(n) {
                        provider.add_receipts(n, vec![mk_receipt()]);
                    }
                }
                prev_hash = bh;
            }
            if prune_below > 0 {
                provider.set_earliest_block_number(prune_below);
            }
            provider
        };

        let mk_api = |provider: MockEthProvider, idx: Option<Arc<Mip16Indexer>>| {
            let eth = EthApiBuilder::new(
                provider.clone(),
                testing_pool(),
                NoopNetwork::default(),
                EthEvmConfig::new(provider.chain_spec()),
            )
            .build();
            Mip16Api::with_indexer_for_test(eth, idx)
        };

        // 1. Pruned fresh startup: blocks 1..=2 lack bodies, earliest=3, blocks 3..=5 available.
        let pruned_prov = build_provider(3, None);
        let idx = Arc::new(Mip16Indexer::open(&dir, &pruned_prov).unwrap());
        let api_idx = mk_api(pruned_prov.clone(), Some(Arc::clone(&idx)));
        let api_raw = mk_api(pruned_prov.clone(), None);
        api_idx.sync_index(&idx).await;
        assert_eq!(idx.engine().indexed_range(), Some((3, 5)));

        // 2. Omitted bound == explicit "earliest" on pruned node.
        let blk_omitted = api_idx.query_blocks(json!({"fields": {"blocks": ["number"]}})).await.unwrap();
        let blk_earliest = api_idx
            .query_blocks(json!({"fromBlock": "earliest", "toBlock": "latest", "fields": {"blocks": ["number"]}}))
            .await
            .unwrap();
        assert_eq!(blk_omitted["fromBlock"]["number"], "0x3");
        assert_eq!(blk_omitted, blk_earliest);

        // 3. Indexed vs unindexed parity (ASC & DESC) on transactions and logs.
        for desc in [false, true] {
            let (fb, tb, ord) = if desc { ("0x5", "0x3", "desc") } else { ("0x3", "0x5", "asc") };
            let tx_req = json!({
                "fromBlock": fb, "toBlock": tb, "order": ord,
                "filter": { "to": format!("{to_addr:#x}") }
            });
            let want_tx = api_raw.query_transactions(tx_req.clone()).await.unwrap();
            let got_tx = api_idx.query_transactions(tx_req).await.unwrap();
            assert_eq!(got_tx["data"]["transactions"].as_array().unwrap().len(), 3);
            assert_eq!(got_tx, want_tx);

            let log_req = json!({
                "fromBlock": fb, "toBlock": tb, "order": ord,
                "filter": { "address": format!("{log_addr:#x}"), "topics": [format!("{topic0:#x}")] }
            });
            let want_lg = api_raw.query_logs(log_req.clone()).await.unwrap();
            let got_lg = api_idx.query_logs(log_req).await.unwrap();
            assert_eq!(got_lg["data"]["logs"].as_array().unwrap().len(), 3);
            assert_eq!(got_lg, want_lg);
        }

        // 4. 0-hit indexed queries over pruned prefix (0x1..0x5) MUST return -32001.
        let miss = format!("{:#x}", Address::repeat_byte(0xde));
        for err in [
            api_idx.query_transactions(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"to": &miss}})).await.unwrap_err(),
            api_idx.query_logs(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"address": &miss}})).await.unwrap_err(),
            api_idx.query_traces(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"from": &miss}})).await.unwrap_err(),
            api_idx.query_transfers(json!({"fromBlock": "0x1", "toBlock": "0x5", "filter": {"from": &miss}})).await.unwrap_err(),
        ] {
            assert_eq!(err.code(), -32001, "expected -32001, got {err:?}");
        }

        // 5. Missing receipts on block 3 while index covers 3..=5: logs & full txs MUST return -32001,
        //    while hash-only txs (no receipt fields) still succeed.
        let no_rc_prov = build_provider(3, Some(3));
        let api_no_rc = mk_api(no_rc_prov, Some(Arc::clone(&idx)));
        let err_lg = api_no_rc
            .query_logs(json!({"fromBlock": "0x3", "toBlock": "0x5", "filter": {"address": &miss}}))
            .await
            .unwrap_err();
        assert_eq!(err_lg.code(), -32001);
        let err_tx = api_no_rc
            .query_transactions(json!({"fromBlock": "0x3", "toBlock": "0x5", "filter": {"to": &miss}}))
            .await
            .unwrap_err();
        assert_eq!(err_tx.code(), -32001);
        let ok_hash_only = api_no_rc
            .query_transactions(json!({
                "fromBlock": "0x3", "toBlock": "0x5",
                "filter": {"to": &miss},
                "fields": {"transactions": ["hash"]}
            }))
            .await
            .unwrap();
        assert!(ok_hash_only["data"]["transactions"].as_array().unwrap().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
