//! Runs `blockchain_test_engine_reorg` scripts against a fresh local Ethereum node.
//!
//! Requests use the fixture's Engine API versions and parameters. Observations go through the
//! node's Ethereum RPC, including its real transaction pool and payload builder. Only the first
//! matching legal outcome's branch runs; transport failures never count as client rejections.

use super::{BAL_PREWARM_THREADS, ENGINE_REQUEST_TIMEOUT, PERSISTENCE_THRESHOLD};
use crate::{
    assert::assert_equal,
    case::{load_json, run_workers},
    models::{
        reorg::{AccountExpectation, Expected, Outcome, PayloadRequest, Step, TxRef},
        ReorgTest,
    },
    result::FixtureResult,
    Error,
};
use alloy_consensus::TxEnvelope;
use alloy_eips::BlockNumberOrTag;
use alloy_primitives::{keccak256, Address, Bytes, B256, U256, U64};
use alloy_provider::{Provider, RootProvider};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_engine::{
    ExecutionPayload, ForkchoiceState, ForkchoiceUpdated, PayloadAttributes,
};
use alloy_rpc_types_eth::Filter;
use alloy_transport::TransportError;
use reth_chainspec::{ChainSpec, EthChainSpec, EthereumHardforks};
use reth_e2e_test_utils::{
    wait::{poll_until_with, PollOpts},
    E2ETestSetupExt,
};
use reth_node_ethereum::{EthEngineTypes, EthereumNode};
use reth_payload_builder::{PayloadBuilderHandle, PayloadId};
use reth_tasks::Runtime;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    future::IntoFuture,
    path::PathBuf,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use tokio::time::timeout;

#[cfg(test)]
mod tests;

const OBSERVATION_POLL: PollOpts =
    PollOpts { timeout: Duration::from_secs(5), interval: Duration::from_millis(250) };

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
    let chain_spec = match test.chain_spec() {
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
            config.engine.persistence_threshold = PERSISTENCE_THRESHOLD;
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
            eth: RootProvider::new(eth),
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
            match runner.head_hash(BlockNumberOrTag::Latest).await {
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
    eth: RootProvider,
    engine: RpcClient,
    /// Absent only in RPC transcript tests, which supply already-built payloads.
    payload_builder: Option<&'a PayloadBuilderHandle<EthEngineTypes>>,
    bound: BTreeMap<String, PayloadRequest>,
    build: Option<Build>,
    step: usize,
    result: &'a mut FixtureResult,
}

struct Build {
    id: PayloadId,
    attributes: PayloadAttributes,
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
        let method = format!("engine_forkchoiceUpdatedV{version}");
        let state = ForkchoiceState { head_block_hash: hash, ..Default::default() };
        let response = request(
            &method,
            self.engine.request::<_, ForkchoiceUpdated>(method.clone(), (state, None::<Value>)),
        )
        .await?;
        assert_equal(response.payload_status.is_valid(), true, "initial forkchoice status")?;
        assert_equal(self.head_hash(BlockNumberOrTag::Number(0)).await?, hash, "genesis hash")?;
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
        self.result.last_block_hash = Some(self.head_hash(BlockNumberOrTag::Latest).await?);
        Ok(())
    }

    async fn execute<'a>(&mut self, step: &'a Step) -> Result<Option<&'a [Step]>, Error> {
        match step {
            Step::NewPayload { block, outcomes } => {
                let payload = self.payload(block)?;
                let method = format!("engine_newPayloadV{}", payload.new_payload_version);
                let response = call(
                    &method,
                    self.engine.request::<_, Value>(method.clone(), json!(payload.params)),
                )
                .await?;
                match &response {
                    Ok(value) => self.result.record_new_payload(self.step, value),
                    Err(err) => {
                        let rpc_error = err
                            .as_error_resp()
                            .ok_or_else(|| Error::engine(&method, err.to_string()))?;
                        self.result.record_new_payload_error(self.step, rpc_error.code, err);
                    }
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
                let state = ForkchoiceState {
                    head_block_hash: target,
                    safe_block_hash: self.resolve(safe)?,
                    finalized_block_hash: self.resolve(finalized)?,
                };
                let method = format!("engine_forkchoiceUpdatedV{version}");
                let response = call(
                    &method,
                    self.engine.request::<_, Value>(method.clone(), (state, payload_attributes)),
                )
                .await?;
                if let Ok(value) = &response {
                    self.build = match (
                        decode::<ForkchoiceUpdated>(value)?.payload_id,
                        payload_attributes,
                    ) {
                        (Some(id), Some(attributes)) => {
                            Some(Build { id, attributes: decode(attributes)? })
                        }
                        _ => None,
                    };
                }
                let moved = if response.is_ok() &&
                    outcomes.expect.iter().any(|outcome| outcome.head_moved.is_some())
                {
                    Some(self.head_hash(BlockNumberOrTag::Latest).await? == target)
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
                for (tag, label) in [
                    (BlockNumberOrTag::Latest, latest),
                    (BlockNumberOrTag::Safe, safe),
                    (BlockNumberOrTag::Finalized, finalized),
                ] {
                    if let Some(label) = label {
                        assert_equal(
                            self.head_hash(tag).await?,
                            self.resolve(label)?,
                            &tag.to_string(),
                        )?;
                    }
                }
            }
            Step::AssertCanonical { blocks } => {
                for (number, label) in blocks {
                    self.canonical(BlockNumberOrTag::Number(number.to()), label.as_deref()).await?;
                }
            }
            Step::AssertState { at, accounts } => {
                self.assert_state(at.as_deref().unwrap_or("latest"), accounts).await?
            }
            Step::AssertReceipt { tx, block, status } => {
                let receipt = request(
                    "eth_getTransactionReceipt",
                    self.eth.get_transaction_receipt(keccak256(self.tx(tx)?)),
                )
                .await?;
                if let Some(block) = block {
                    let receipt = receipt
                        .ok_or_else(|| Error::Assertion("missing transaction receipt".into()))?;
                    assert_equal(receipt.block_hash, Some(self.resolve(block)?), "receipt block")?;
                    if let Some(status) = status {
                        assert_equal(
                            U64::from(u64::from(receipt.status())),
                            *status,
                            "receipt status",
                        )?;
                    }
                } else {
                    assert_equal(receipt.is_none(), true, "absent receipt")?;
                }
            }
            Step::AssertLogs { address, from_block, to_block, blocks } => {
                let mut filter = Filter::new()
                    .from_block(from_block.unwrap_or(BlockNumberOrTag::Earliest))
                    .to_block(to_block.unwrap_or(BlockNumberOrTag::Latest));
                if let Some(address) = address {
                    filter = filter.address(*address);
                }
                let logs = request("eth_getLogs", self.eth.get_logs(&filter)).await?;
                let mut got = logs.iter().map(|log| log.block_hash).collect::<Vec<_>>();
                let mut want = blocks
                    .iter()
                    .map(|label| self.resolve(label).map(Some))
                    .collect::<Result<Vec<_>, _>>()?;
                got.sort_unstable();
                want.sort_unstable();
                assert_equal(got, want, "log blocks")?;
            }
            Step::SendRawTransaction { tx, expect } => {
                let raw = self.tx(tx)?;
                let response =
                    call("eth_sendRawTransaction", self.eth.send_raw_transaction(&raw)).await?;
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

    async fn head_hash(&self, tag: BlockNumberOrTag) -> Result<B256, Error> {
        let block = request("eth_getBlockByNumber", self.eth.get_block_by_number(tag)).await?;
        block
            .map(|block| block.header.hash)
            .ok_or_else(|| Error::Assertion(format!("missing {tag} block")))
    }

    async fn canonical(&self, number: BlockNumberOrTag, label: Option<&str>) -> Result<(), Error> {
        let block = request("eth_getBlockByNumber", self.eth.get_block_by_number(number)).await?;
        let got = block.map(|block| block.header.hash);
        let want = label.map(|label| self.resolve(label)).transpose()?;
        assert_equal(got, want, &format!("canonical block {number}"))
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
        // Presence constraints must observe the original fields, including validationError on
        // non-INVALID responses, which a typed PayloadStatus would discard.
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
            poll_until_with(
                OBSERVATION_POLL,
                "payload transaction inclusion/exclusion conditions",
                || async {
                    let payload = builder
                        .best_payload(build.id)
                        .await
                        .ok_or_else(|| Error::Assertion(format!("no payload job {}", build.id)))?
                        .map_err(|err| Error::engine("reading best payload", err))?;
                    let hashes = payload
                        .block()
                        .body()
                        .transactions
                        .iter()
                        .map(|tx| *tx.tx_hash())
                        .collect::<Vec<_>>();
                    Ok(transactions_match(&hashes, &include, &exclude).then_some(()))
                },
            )
            .await
            .map_err(|err| Error::engine("waiting for built payload", err))?;
        }
        let method = format!("engine_getPayloadV{version}");
        let response =
            request(&method, self.engine.request::<_, Value>(method.clone(), (build.id,))).await?;
        let payload = decode::<ExecutionPayload>(if version == U64::from(1) {
            &response
        } else {
            &response["executionPayload"]
        })?;
        let hashes = payload.transactions().iter().map(keccak256).collect::<Vec<_>>();
        if !transactions_match(&hashes, &include, &exclude) {
            return Err(Error::Assertion(
                "built payload transaction inclusion/exclusion mismatch".into(),
            ))
        }
        assert_equal(payload.parent_hash(), self.resolve(parent)?, "built payload parent")?;
        assert_equal(payload.timestamp(), build.attributes.timestamp, "built payload timestamp")?;
        assert_equal(
            payload.prev_randao(),
            build.attributes.prev_randao,
            "built payload prevRandao",
        )?;
        let hash = payload.block_hash();
        for previous in self.bound.keys() {
            if self.resolve(previous)? == hash {
                return Err(Error::Assertion(format!("built payload already bound to {previous:?}")))
            }
        }
        let timestamp = payload.timestamp();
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
        // Bind the RPC result, which may have improved since the best_payload observation.
        let mut params = vec![json!(payload)];
        if new_payload_version >= 3 {
            let block = payload
                .try_into_block::<TxEnvelope>()
                .map_err(|err| Error::engine("decoding built payload", err))?;
            let hashes = block.body.blob_versioned_hashes_iter().copied().collect::<Vec<_>>();
            params.push(json!(hashes));
            params.push(json!(build.attributes.parent_beacon_block_root));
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
            BlockNumberOrTag::Latest
        } else {
            let number = if at == "genesis" {
                self.test.genesis_block_header.number
            } else {
                decode::<U256>(&self.execution_payload(at)?["blockNumber"])?
            };
            let number = BlockNumberOrTag::Number(
                number.try_into().map_err(|err| Error::engine("state block number", err))?,
            );
            self.canonical(number, Some(at)).await?;
            number
        };
        for (address, expected) in accounts {
            if let Some(balance) = expected.balance {
                let got =
                    request("eth_getBalance", self.eth.get_balance(*address).block_id(at.into()))
                        .await?;
                assert_equal(got, balance, &format!("balance of {address}"))?;
            }
            if let Some(nonce) = expected.nonce {
                let got = request(
                    "eth_getTransactionCount",
                    self.eth.get_transaction_count(*address).block_id(at.into()),
                )
                .await?;
                assert_equal(U256::from(got), nonce, &format!("nonce of {address}"))?;
            }
            if let Some(code) = &expected.code {
                let got =
                    request("eth_getCode", self.eth.get_code_at(*address).block_id(at.into()))
                        .await?;
                assert_equal(&got, code, &format!("code of {address}"))?;
            }
            if let Some(storage) = &expected.storage {
                for (key, value) in storage {
                    let got = request(
                        "eth_getStorageAt",
                        self.eth.get_storage_at(*address, *key).block_id(at.into()),
                    )
                    .await?;
                    assert_equal(got, *value, &format!("storage {key} of {address}"))?;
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
        let hash = keccak256(self.tx(tx)?);
        let status = |tx: &Option<alloy_rpc_types_eth::Transaction>| match tx {
            None => "dropped",
            Some(tx) if tx.block_hash.is_none() => "pending",
            Some(_) => "included",
        };
        // RPC failures are values here; only the polling timeout permits a fallback observation.
        let preferred_tx = poll_until_with(OBSERVATION_POLL, preferred, || async {
            Ok(
                match request("eth_getTransactionByHash", self.eth.get_transaction_by_hash(hash))
                    .await
                {
                    Ok(tx) => (status(&tx) == preferred).then_some(Ok(tx)),
                    Err(err) => Some(Err(err)),
                },
            )
        })
        .await;
        let tx = match preferred_tx {
            Ok(tx) => tx?,
            Err(_) => {
                request("eth_getTransactionByHash", self.eth.get_transaction_by_hash(hash)).await?
            }
        };
        let status = status(&tx);
        if !expect.iter().any(|want| want == status) {
            return Err(Error::Assertion(format!("transaction is {status}, expected {expect:?}")))
        }
        if let Some(tx) = tx &&
            let Some(label) = included_in &&
            status == "included"
        {
            assert_equal(tx.block_hash, Some(self.resolve(label)?), "transaction inclusion block")?;
        }
        Ok(())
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

async fn call<T>(
    method: &str,
    rpc: impl IntoFuture<Output = Result<T, TransportError>>,
) -> Result<Result<T, TransportError>, Error> {
    let response = timeout(ENGINE_REQUEST_TIMEOUT, rpc.into_future())
        .await
        .map_err(|err| Error::engine(format!("{method} timed out"), err))?;
    match response {
        Err(err) if err.as_error_resp().is_none() => Err(Error::engine(method, err)),
        response => Ok(response),
    }
}

async fn request<T>(
    method: &str,
    rpc: impl IntoFuture<Output = Result<T, TransportError>>,
) -> Result<T, Error> {
    call(method, rpc).await?.map_err(|err| Error::engine(method, err))
}
