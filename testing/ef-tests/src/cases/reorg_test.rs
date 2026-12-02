//! Runs `blockchain_test_engine_reorg` scripts against a fresh local Ethereum node.
//!
//! Requests use the fixture's Engine API versions and parameters. Observations go through the
//! node's Ethereum RPC, including its real transaction pool and payload builder. Only the first
//! matching legal outcome's branch runs; transport failures never count as client rejections.

use self::models::{AccountExpectation, Expected, Outcome, PayloadRequest, ReorgTest, Step, TxRef};
use crate::{
    case::{load_json, run_workers},
    models::fixture_chain_spec,
    result::{FixtureResult, Rejection},
    Error,
};
use alloy_consensus::{Transaction, TxEnvelope};
use alloy_eips::eip2718::{Decodable2718, Encodable2718};
use alloy_primitives::{keccak256, Address, Bytes, B256, U256, U64};
use alloy_rpc_client::RpcClient;
use alloy_transport::TransportError;
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks};
use reth_e2e_test_utils::E2ETestSetupExt;
use reth_node_ethereum::{EthEngineTypes, EthereumNode};
use reth_payload_builder::{PayloadBuilderHandle, PayloadId};
use reth_tasks::Runtime;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::time::{sleep, timeout, Instant};

mod models;

#[cfg(test)]
mod tests;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(250);
const BAL_PREWARM_THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

/// Runs reorg fixtures on independent local nodes, with at most `workers` fixtures in flight.
///
/// Each node uses the fixture's genesis and fork schedule, a temporary datadir and the requested
/// storage layout and executor. File loading errors go to `on_result`; shutdown errors also stop
/// that worker and are returned so a broken harness cannot be mistaken for a fixture verdict.
pub fn run_fixtures(
    files: Vec<PathBuf>,
    bal_sequential: bool,
    storage_v2: bool,
    workers: usize,
    on_result: &(dyn Fn(Result<FixtureResult, Error>) + Sync),
) -> Result<(), Error> {
    let cleanup_error = Mutex::new(None);
    run_workers(files, workers, |files| {
        let runtime = Runtime::test();
        for path in files {
            let tests = match load_json::<BTreeMap<String, ReorgTest>>(&path) {
                Ok(tests) => tests,
                Err(err) => {
                    on_result(Err(err));
                    continue
                }
            };
            for (name, test) in tests {
                let mut result = FixtureResult::new(name, format!("{:?}", test.network), Ok(()));
                let (verdict, shutdown) = runtime.handle().block_on(run_fixture(
                    &test,
                    bal_sequential,
                    storage_v2,
                    &mut result,
                ));
                result.pass = verdict.is_ok();
                result.error = verdict.err().map(|err| err.to_string()).unwrap_or_default();
                on_result(Ok(result));
                if let Err(err) = shutdown {
                    cleanup_error.lock().unwrap_or_else(PoisonError::into_inner).get_or_insert(err);
                    return
                }
            }
        }
    });
    cleanup_error.into_inner().unwrap_or_else(PoisonError::into_inner).map_or(Ok(()), Err)
}

async fn run_fixture(
    test: &ReorgTest,
    bal_sequential: bool,
    storage_v2: bool,
    result: &mut FixtureResult,
) -> (Result<(), Error>, Result<(), Error>) {
    if let Err(err) = test.validate() {
        return (Err(err), Ok(()))
    }
    let chain_spec =
        match fixture_chain_spec(&test.genesis_block_header, &test.pre, test.network, &test.config)
        {
            Ok(spec) => Arc::new(spec),
            Err(err) => return (Err(err.into()), Ok(())),
        };
    let genesis_hash = chain_spec.genesis_hash();
    if genesis_hash != test.genesis_block_header.hash {
        return (
            Err(Error::Assertion(format!(
                "genesis hash mismatch: got {genesis_hash}, expected {}",
                test.genesis_block_header.hash
            ))),
            Ok(()),
        )
    }
    let node = EthereumNode::test_setup(1, chain_spec.clone())
        .with_initial_forkchoice(false)
        .with_connect_nodes(false)
        .with_restartable_nodes()
        .with_storage_v2(storage_v2)
        .with_node_config_modifier(move |mut config| {
            config.engine.bal_parallel_execution_disabled = bal_sequential;
            // Match enginetest's retention: fixture reorgs do not require peer backfill or a
            // disk unwind, and shutdown still exercises persistence and database cleanup.
            config.engine.persistence_threshold = super::engine_test::PERSISTENCE_THRESHOLD;
            config
        })
        .with_tree_config_modifier(|config| config.with_bal_prewarm_threads(BAL_PREWARM_THREADS))
        .build_single()
        .await;
    let (node, _) = match node {
        Ok(node) => node,
        Err(err) => return (Err(Error::engine("starting reorg fixture node", err)), Ok(())),
    };
    let verdict = async {
        let eth =
            node.rpc_client().ok_or_else(|| Error::Assertion("missing Ethereum RPC".into()))?;
        let engine = node.auth_server_handle().http_client();
        let mut runner = Runner {
            test,
            chain_spec: &chain_spec,
            eth,
            engine,
            payload_builder: Some(&node.inner.payload_builder_handle),
            bound: BTreeMap::new(),
            build: None,
            step: 0,
            result,
        };
        runner.initialize().await?;
        let verdict = runner.run(&test.steps).await;
        if verdict.is_err() {
            match runner.head_hash("latest").await {
                Ok(hash) => runner.result.last_block_hash = Some(hash),
                Err(err) => tracing::debug!(target: "ef_tests::reorg", %err, "cannot read head after failure"),
            }
        }
        verdict
    }
    .await;
    // Always stop the node, including after a failed assertion or RPC request.
    let shutdown = node
        .stop()
        .await
        .map(drop)
        .map_err(|err| Error::engine("stopping reorg fixture node", err));
    (verdict, shutdown)
}

struct Runner<'a> {
    test: &'a ReorgTest,
    chain_spec: &'a ChainSpec,
    eth: RpcClient,
    engine: RpcClient,
    /// Absent only in RPC transcript tests, which supply already-built payloads.
    payload_builder: Option<&'a PayloadBuilderHandle<EthEngineTypes>>,
    bound: BTreeMap<String, PayloadRequest>,
    build: Option<Build>,
    step: usize,
    result: &'a mut FixtureResult,
}

struct Build {
    id: Value,
    attributes: Value,
}

impl Runner<'_> {
    async fn initialize(&mut self) -> Result<(), Error> {
        for label in self.test.blocks.keys() {
            check_label(label)?;
        }
        let timestamp = self.chain_spec.genesis_header().timestamp;
        let version = if self.chain_spec.is_amsterdam_active_at_timestamp(timestamp) {
            4
        } else if self.chain_spec.is_cancun_active_at_timestamp(timestamp) {
            3
        } else if self.chain_spec.is_shanghai_active_at_timestamp(timestamp) {
            2
        } else {
            1
        };
        let hash = self.test.genesis_block_header.hash;
        let response = request(
            &self.engine,
            &format!("engine_forkchoiceUpdatedV{version}"),
            json!([{
            "headBlockHash": hash, "safeBlockHash": B256::ZERO, "finalizedBlockHash": B256::ZERO,
        }, null]),
        )
        .await?;
        check_eq(
            &response["payloadStatus"]["status"],
            &json!("VALID"),
            "initial forkchoice status",
        )?;
        let genesis = request(&self.eth, "eth_getBlockByNumber", json!(["0x0", false])).await?;
        check_eq(&decode::<B256>(&genesis["hash"])?, &hash, "genesis hash")?;
        self.result.last_block_hash = Some(hash);
        Ok(())
    }

    async fn run(&mut self, steps: &[Step]) -> Result<(), Error> {
        // An explicit stack preserves depth-first branch ordering without recursive async futures.
        let mut pending = vec![steps.iter()];
        while let Some(iter) = pending.last_mut() {
            let Some(step) = iter.next() else {
                pending.pop();
                continue
            };
            self.step += 1;
            tracing::debug!(target: "ef_tests::reorg", step = self.step, ?step, "running step");
            let branch = self
                .execute(step)
                .await
                .map_err(|err| Error::engine(format!("step {}", self.step), err))?;
            if let Some(branch) = branch {
                pending.push(branch.iter());
            }
        }
        self.result.last_block_hash = Some(self.head_hash("latest").await?);
        Ok(())
    }

    async fn execute<'a>(&mut self, step: &'a Step) -> Result<Option<&'a [Step]>, Error> {
        match step {
            Step::NewPayload { block, outcomes } => {
                let payload = self.payload(block)?;
                let method = format!("engine_newPayloadV{}", payload.new_payload_version);
                let response = call(&self.engine, &method, json!(payload.params)).await?;
                if let Ok(value) = &response {
                    self.result.last_payload_status = value["status"].as_str().map(str::to_string);
                }
                if let Err(err) = &response {
                    self.result.last_payload_status =
                        err.as_error_resp().map(|err| format!("error {}", err.code));
                    self.result.rejections.push(Rejection {
                        index: self.step,
                        hash: None,
                        error: err.to_string(),
                    });
                } else if let Ok(value) = &response &&
                    matches!(value["status"].as_str(), Some("INVALID" | "INVALID_BLOCK_HASH"))
                {
                    self.result.rejections.push(Rejection {
                        index: self.step,
                        hash: None,
                        error: value["validationError"].as_str().unwrap_or_default().to_string(),
                    });
                }
                return self.select(outcomes, &response, None, false)
            }
            Step::ForkchoiceUpdated {
                head,
                safe,
                finalized,
                version,
                payload_attributes,
                outcomes,
            } => {
                let target = self.resolve(head)?;
                let response = call(&self.engine, &format!("engine_forkchoiceUpdatedV{version}"), json!([{
                    "headBlockHash": target, "safeBlockHash": self.resolve(safe)?, "finalizedBlockHash": self.resolve(finalized)?,
                }, payload_attributes])).await?;
                if let Ok(value) = &response {
                    self.build = match (
                        value.get("payloadId").filter(|id| !id.is_null()),
                        payload_attributes,
                    ) {
                        (Some(id), Some(attributes)) => {
                            Some(Build { id: id.clone(), attributes: attributes.clone() })
                        }
                        _ => None,
                    };
                }
                let moved = if response.is_ok() &&
                    outcomes.expect.iter().any(|outcome| outcome.head_moved.is_some())
                {
                    Some(self.head_hash("latest").await? == target)
                } else {
                    None
                };
                return self.select(outcomes, &response, moved, true)
            }
            Step::GetPayload {
                bind,
                version,
                parent,
                transactions_include,
                transactions_exclude,
            } => {
                self.get_payload(
                    bind,
                    *version,
                    parent,
                    transactions_include,
                    transactions_exclude,
                )
                .await?;
            }
            Step::AssertHead { latest, safe, finalized } => {
                for (tag, label) in [("latest", latest), ("safe", safe), ("finalized", finalized)] {
                    if let Some(label) = label {
                        check_eq(&self.head_hash(tag).await?, &self.resolve(label)?, tag)?;
                    }
                }
            }
            Step::AssertCanonical { blocks } => {
                for (number, label) in blocks {
                    self.canonical(&format!("{number:#x}"), label.as_deref()).await?;
                }
            }
            Step::AssertState { at, accounts } => self.assert_state(at, accounts).await?,
            Step::AssertReceipt { tx, block, status } => {
                let receipt = request(
                    &self.eth,
                    "eth_getTransactionReceipt",
                    json!([keccak256(self.tx(tx)?)]),
                )
                .await?;
                if let Some(block) = block {
                    check_eq(
                        &decode::<B256>(&receipt["blockHash"])?,
                        &self.resolve(block)?,
                        "receipt block",
                    )?;
                    if let Some(status) = status {
                        check_eq(&decode::<U64>(&receipt["status"])?, status, "receipt status")?;
                    }
                } else {
                    check_eq(&receipt, &Value::Null, "absent receipt")?;
                }
            }
            Step::AssertLogs { address, from_block, to_block, blocks } => {
                let mut filter = json!({"fromBlock": from_block, "toBlock": to_block});
                if let Some(address) = address {
                    filter["address"] = json!(address);
                }
                let logs = request(&self.eth, "eth_getLogs", json!([filter])).await?;
                let mut got = decode::<Vec<Value>>(&logs)?
                    .iter()
                    .map(|log| decode::<B256>(&log["blockHash"]))
                    .collect::<Result<Vec<_>, _>>()?;
                let mut want = blocks
                    .iter()
                    .map(|label| self.resolve(label))
                    .collect::<Result<Vec<_>, _>>()?;
                got.sort_unstable();
                want.sort_unstable();
                check_eq(&got, &want, "log blocks")?;
            }
            Step::SendRawTransaction { tx, expect } => {
                let response =
                    call(&self.eth, "eth_sendRawTransaction", json!([self.tx(tx)?])).await?;
                let status = if response.is_ok() { "accepted" } else { "rejected" };
                if !expect.iter().any(|want| want == status) {
                    return Err(Error::Assertion(format!(
                        "transaction {status}: {response:?}, expected {expect:?}"
                    )))
                }
            }
            Step::AssertTxStatus { tx, expect, included_in } => {
                self.assert_tx_status(tx, expect, included_in.as_deref()).await?;
            }
        }
        Ok(None)
    }

    fn payload(&self, label: &str) -> Result<&PayloadRequest, Error> {
        self.bound
            .get(label)
            .or_else(|| self.test.blocks.get(label).map(|block| &block.payload))
            .ok_or_else(|| Error::Assertion(format!("unknown block label {label:?}")))
    }

    fn resolve(&self, label: &str) -> Result<B256, Error> {
        match label {
            "genesis" => Ok(self.test.genesis_block_header.hash),
            "zero" => Ok(B256::ZERO),
            _ => decode(&self.execution_payload(label)?["blockHash"]),
        }
    }

    fn execution_payload(&self, label: &str) -> Result<&Value, Error> {
        self.payload(label)?
            .params
            .first()
            .ok_or_else(|| Error::Assertion(format!("block {label:?} has no payload parameters")))
    }

    fn tx(&self, tx: &TxRef) -> Result<Bytes, Error> {
        let index = usize::try_from(tx.index.to::<u64>())
            .map_err(|err| Error::engine("transaction index", err))?;
        let raw = self.execution_payload(&tx.block)?["transactions"]
            .get(index)
            .ok_or_else(|| Error::Assertion(format!("missing transaction {}:{index}", tx.block)))?;
        decode(raw)
    }

    async fn head_hash(&self, tag: &str) -> Result<B256, Error> {
        let block = request(&self.eth, "eth_getBlockByNumber", json!([tag, false])).await?;
        decode(&block["hash"])
    }

    async fn canonical(&self, number: &str, label: Option<&str>) -> Result<(), Error> {
        let block = request(&self.eth, "eth_getBlockByNumber", json!([number, false])).await?;
        let got = if block.is_null() { None } else { Some(decode::<B256>(&block["hash"])?) };
        let want = label.map(|label| self.resolve(label)).transpose()?;
        check_eq(&got, &want, &format!("canonical block {number}"))
    }

    fn select<'a>(
        &self,
        expected: &'a Expected,
        response: &Result<Value, TransportError>,
        moved: Option<bool>,
        forkchoice: bool,
    ) -> Result<Option<&'a [Step]>, Error> {
        for outcome in &expected.expect {
            if self.matches(outcome, response, moved, forkchoice)? {
                tracing::info!(target: "ef_tests::reorg", step = self.step, outcome = outcome.id, disputed = outcome.disputed, "matched outcome");
                return Ok(expected.branches.get(&outcome.id).map(Vec::as_slice))
            }
        }
        Err(Error::Assertion(format!(
            "response {response:?}, headMoved={moved:?} matches no legal outcome: {:?}",
            expected.expect
        )))
    }

    fn matches(
        &self,
        outcome: &Outcome,
        response: &Result<Value, TransportError>,
        moved: Option<bool>,
        forkchoice: bool,
    ) -> Result<bool, Error> {
        if let Some(code) = outcome.error_code {
            return Ok(response
                .as_ref()
                .err()
                .and_then(|err| err.as_error_resp())
                .is_some_and(|err| err.code == code))
        }
        if outcome.any_error == Some(true) {
            return Ok(response.is_err())
        }
        let Ok(response) = response else { return Ok(false) };
        let status = if forkchoice { &response["payloadStatus"] } else { response };
        if outcome.status.as_deref().is_some_and(|want| status["status"].as_str() != Some(want)) {
            return Ok(false)
        }
        if let Some(want) = &outcome.latest_valid_hash {
            if want == "null" {
                if !status["latestValidHash"].is_null() {
                    return Ok(false)
                }
            } else if want != "any" &&
                decode::<Option<B256>>(&status["latestValidHash"])? != Some(self.resolve(want)?)
            {
                return Ok(false)
            }
        }
        // The Engine API requires a null latestValidHash for every SYNCING response.
        if status["status"] == "SYNCING" && !status["latestValidHash"].is_null() {
            return Ok(false)
        }
        match outcome.validation_error.as_deref() {
            Some("required") if status["validationError"].is_null() => return Ok(false),
            Some("none") if !status["validationError"].is_null() => return Ok(false),
            None | Some("required" | "none") => {}
            Some(value) => {
                return Err(Error::Assertion(format!(
                    "unknown validationError constraint {value:?}"
                )))
            }
        }
        match outcome.payload_id.as_deref() {
            Some("nonNull") if response["payloadId"].is_null() => return Ok(false),
            Some("null") if !response["payloadId"].is_null() => return Ok(false),
            None | Some("nonNull" | "null") => {}
            Some(value) => {
                return Err(Error::Assertion(format!("unknown payloadId constraint {value:?}")))
            }
        }
        Ok(outcome.head_moved.is_none_or(|want| moved == Some(want)))
    }

    async fn get_payload(
        &mut self,
        bind: &str,
        version: U64,
        parent: &str,
        include: &[TxRef],
        exclude: &[TxRef],
    ) -> Result<(), Error> {
        check_label(bind)?;
        if self.bound.contains_key(bind) || self.test.blocks.contains_key(bind) {
            return Err(Error::Assertion(format!("block label {bind:?} is already bound")))
        }
        let build = self
            .build
            .as_ref()
            .ok_or_else(|| Error::Assertion("getPayload has no payloadId".into()))?;
        let include =
            include.iter().map(|tx| self.tx(tx).map(keccak256)).collect::<Result<Vec<_>, _>>()?;
        let exclude =
            exclude.iter().map(|tx| self.tx(tx).map(keccak256)).collect::<Result<Vec<_>, _>>()?;
        // getPayload may terminate its build job and cache the result. Observe the unfinished
        // job without resolving it, so an early empty response cannot freeze the build forever.
        if let Some(builder) = self.payload_builder {
            let id = decode::<PayloadId>(&build.id)?;
            let deadline = Instant::now() + OBSERVATION_TIMEOUT;
            loop {
                let payload = timeout(REQUEST_TIMEOUT, builder.best_payload(id))
                    .await
                    .map_err(|err| Error::engine("waiting for built payload", err))?
                    .ok_or_else(|| Error::Assertion(format!("no payload job {id}")))?
                    .map_err(|err| Error::engine("reading best payload", err))?;
                let hashes = payload
                    .block()
                    .body()
                    .transactions
                    .iter()
                    .map(|tx| keccak256(tx.encoded_2718()))
                    .collect::<Vec<_>>();
                if transactions_match(&hashes, &include, &exclude) {
                    break
                }
                if Instant::now() >= deadline {
                    return Err(Error::Assertion("payload builder did not reach the transaction inclusion/exclusion conditions".into()))
                }
                sleep(POLL_INTERVAL).await;
            }
        }
        let response =
            request(&self.engine, &format!("engine_getPayloadV{version}"), json!([build.id]))
                .await?;
        let payload =
            if version == U64::from(1) { &response } else { &response["executionPayload"] };
        let hashes = decode::<Vec<Bytes>>(&payload["transactions"])?
            .iter()
            .map(keccak256)
            .collect::<Vec<_>>();
        if !transactions_match(&hashes, &include, &exclude) {
            return Err(Error::Assertion(
                "built payload transaction inclusion/exclusion mismatch".into(),
            ))
        }
        check_eq(
            &decode::<B256>(&payload["parentHash"])?,
            &self.resolve(parent)?,
            "built payload parent",
        )?;
        check_eq(
            &decode::<U64>(&payload["timestamp"])?,
            &decode::<U64>(&build.attributes["timestamp"])?,
            "built payload timestamp",
        )?;
        check_eq(
            &decode::<B256>(&payload["prevRandao"])?,
            &decode::<B256>(&build.attributes["prevRandao"])?,
            "built payload prevRandao",
        )?;
        let hash = decode::<B256>(&payload["blockHash"])?;
        for previous in self.bound.keys() {
            if self.resolve(previous)? == hash {
                return Err(Error::Assertion(format!("built payload already bound to {previous:?}")))
            }
        }
        let timestamp = decode::<U64>(&payload["timestamp"])?.to::<u64>();
        let new_payload_version = if self.chain_spec.is_amsterdam_active_at_timestamp(timestamp) {
            5u64
        } else if self.chain_spec.is_prague_active_at_timestamp(timestamp) {
            4
        } else if self.chain_spec.is_cancun_active_at_timestamp(timestamp) {
            3
        } else if self.chain_spec.is_shanghai_active_at_timestamp(timestamp) {
            2
        } else {
            1
        };
        let mut params = vec![payload.clone()];
        if new_payload_version >= 3 {
            let mut hashes = Vec::new();
            for raw in decode::<Vec<Bytes>>(&payload["transactions"])? {
                let tx = TxEnvelope::decode_2718(&mut raw.as_ref())
                    .map_err(|err| Error::engine("decoding built transaction", err))?;
                if let Some(tx_hashes) = tx.blob_versioned_hashes() {
                    hashes.extend_from_slice(tx_hashes);
                }
            }
            params.push(json!(hashes));
            params.push(build.attributes["parentBeaconBlockRoot"].clone());
        }
        if new_payload_version >= 4 {
            params.push(response["executionRequests"].clone());
        }
        self.bound.insert(
            bind.to_string(),
            PayloadRequest { params, new_payload_version: U64::from(new_payload_version) },
        );
        Ok(())
    }

    async fn assert_state(
        &self,
        at: &str,
        accounts: &BTreeMap<Address, AccountExpectation>,
    ) -> Result<(), Error> {
        let at = if at == "latest" {
            at.to_string()
        } else {
            let number = if at == "genesis" {
                self.test.genesis_block_header.number
            } else {
                decode::<U256>(&self.execution_payload(at)?["blockNumber"])?
            };
            let number = format!("{number:#x}");
            self.canonical(&number, Some(at)).await?;
            number
        };
        for (address, expected) in accounts {
            if let Some(balance) = expected.balance {
                let got = request(&self.eth, "eth_getBalance", json!([address, at])).await?;
                check_eq(&decode::<U256>(&got)?, &balance, &format!("balance of {address}"))?;
            }
            if let Some(nonce) = expected.nonce {
                let got =
                    request(&self.eth, "eth_getTransactionCount", json!([address, at])).await?;
                check_eq(&decode::<U64>(&got)?, &nonce, &format!("nonce of {address}"))?;
            }
            if let Some(code) = &expected.code {
                let got = request(&self.eth, "eth_getCode", json!([address, at])).await?;
                check_eq(&decode::<Bytes>(&got)?, code, &format!("code of {address}"))?;
            }
            if let Some(storage) = &expected.storage {
                for (key, value) in storage {
                    let got =
                        request(&self.eth, "eth_getStorageAt", json!([address, key, at])).await?;
                    check_eq(
                        &decode::<B256>(&got)?,
                        value,
                        &format!("storage {key} of {address}"),
                    )?;
                }
            }
        }
        Ok(())
    }

    async fn assert_tx_status(
        &self,
        tx: &TxRef,
        expect: &[String],
        included_in: Option<&str>,
    ) -> Result<(), Error> {
        let preferred = expect
            .first()
            .ok_or_else(|| Error::Assertion("assertTxStatus has no expected statuses".into()))?;
        let deadline = Instant::now() + OBSERVATION_TIMEOUT;
        loop {
            let tx =
                request(&self.eth, "eth_getTransactionByHash", json!([keccak256(self.tx(tx)?)]))
                    .await?;
            let status = if tx.is_null() {
                "dropped"
            } else if tx["blockHash"].is_null() {
                "pending"
            } else {
                "included"
            };
            if status == preferred || Instant::now() >= deadline {
                if !expect.iter().any(|want| want == status) {
                    return Err(Error::Assertion(format!(
                        "transaction is {status}, expected {expect:?}"
                    )))
                }
                if status == "included" &&
                    let Some(label) = included_in
                {
                    check_eq(
                        &decode::<B256>(&tx["blockHash"])?,
                        &self.resolve(label)?,
                        "transaction inclusion block",
                    )?;
                }
                return Ok(())
            }
            sleep(POLL_INTERVAL).await;
        }
    }
}

fn check_label(label: &str) -> Result<(), Error> {
    if matches!(label, "genesis" | "zero" | "latest" | "null" | "any") {
        return Err(Error::Assertion(format!("reserved block label {label:?}")))
    }
    Ok(())
}

fn transactions_match(hashes: &[B256], include: &[B256], exclude: &[B256]) -> bool {
    include.iter().all(|hash| hashes.contains(hash)) &&
        exclude.iter().all(|hash| !hashes.contains(hash))
}

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, Error> {
    serde_json::from_value(value.clone())
        .map_err(|err| Error::engine(format!("decoding {value}"), err))
}

fn check_eq<T: std::fmt::Debug + PartialEq>(got: &T, want: &T, what: &str) -> Result<(), Error> {
    if got != want {
        return Err(Error::Assertion(format!("{what}: got {got:?}, expected {want:?}")))
    }
    Ok(())
}

async fn call(
    client: &RpcClient,
    method: &str,
    params: Value,
) -> Result<Result<Value, TransportError>, Error> {
    let response = timeout(REQUEST_TIMEOUT, client.request::<_, Value>(method.to_string(), params))
        .await
        .map_err(|err| Error::engine(format!("{method} timed out"), err))?;
    match response {
        Err(err) if err.as_error_resp().is_none() => Err(Error::engine(method, err)),
        response => Ok(response),
    }
}

async fn request(client: &RpcClient, method: &str, params: Value) -> Result<Value, Error> {
    call(client, method, params).await?.map_err(|err| Error::engine(method, err))
}
