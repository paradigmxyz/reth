//! Execution APIs compatibility tests using Reth's end-to-end node harness.

use alloy_genesis::Genesis;
use eyre::{eyre, Result};
use reth_chainspec::ChainSpec;
use reth_e2e_test_utils::testsuite::{
    setup::{NetworkSetup, Setup},
    TestBuilder,
};
use reth_node_core::args::DefaultRpcServerArgs;
use reth_node_ethereum::{EthEngineTypes, EthereumNode};
use reth_rpc_e2e_tests::rpc_compat::InitializeFromExecutionApis;
use reth_rpc_server_types::{constants::MAX_ETH_PROOF_WINDOW, RethRpcModule};
use std::sync::Arc;

mod case;
mod config;
mod matcher;
mod report;
mod runner;
mod schema;
mod script;

pub use config::RunConfig;

/// Checks the selected fixtures and policy, then imports their chain and runs them unless --check.
/// Unexpected failures and unexpected passes return an error after writing both reports.
pub async fn run(config: RunConfig) -> Result<()> {
    let fixture_tests = config.fixture.join("tests");
    for file in ["genesis.json", "chain.rlp", "headfcu.json"] {
        if !reth_fs_util::metadata(fixture_tests.join(file))?.is_file() {
            return Err(eyre!("missing fixture file {file}"))
        }
    }
    let tests = case::discover(&fixture_tests)?;
    let expected = config::expected_failures(
        &reth_fs_util::read_to_string(&config.expected_failures)?,
        &tests.iter().map(|test| test.id.as_str()).collect(),
    )?;
    let tests = tests.into_iter().filter(|test| config.selected(&test.id)).collect::<Vec<_>>();
    if tests.is_empty() {
        return Err(eyre!("fixture selection is empty"))
    }
    let schemas = Arc::new(schema::SchemaCatalog::load(&config.fixture)?);
    if config.check {
        println!("Validated {} fixtures", tests.len());
        return Ok(())
    }
    DefaultRpcServerArgs::default()
        .with_rpc_compute_state_root_for_eth_simulate(true)
        .with_rpc_eth_proof_window(MAX_ETH_PROOF_WINDOW)
        .with_http_api(Some(RethRpcModule::modules().into_iter().collect()))
        .try_init()
        .map_err(|_| {
            eyre!("RPC server defaults were initialized before the compatibility runner")
        })?;
    let genesis = reth_fs_util::read_json_file::<Genesis>(&fixture_tests.join("genesis.json"))?;
    let setup = Setup::<EthEngineTypes>::default()
        .with_chain_spec(Arc::new(ChainSpec::from(genesis)))
        .with_network(NetworkSetup::single_node());
    TestBuilder::new()
        .with_setup_and_import(setup, fixture_tests.join("chain.rlp"))
        .with_action(
            InitializeFromExecutionApis::new()
                .with_fcu_json(fixture_tests.join("headfcu.json").to_string_lossy()),
        )
        .with_action(runner::RunRpcCompatTests { config, tests, expected, schemas })
        .run::<EthereumNode>()
        .await
}
