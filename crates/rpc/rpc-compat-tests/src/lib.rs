//! Execution APIs compatibility tests using Reth's end-to-end node harness.

use alloy_genesis::Genesis;
use eyre::{eyre, Context, Result};
use reth_chainspec::ChainSpec;
use reth_e2e_test_utils::testsuite::{
    setup::{NetworkSetup, Setup},
    TestBuilder,
};
use reth_node_core::args::DefaultRpcServerArgs;
use reth_node_ethereum::{EthEngineTypes, EthereumNode};
use reth_rpc_e2e_tests::rpc_compat::InitializeFromExecutionApis;
use reth_rpc_server_types::{constants::MAX_ETH_PROOF_WINDOW, RethRpcModule};
use std::{fs, path::Path, sync::Arc};

mod case;
mod config;
mod matcher;
mod report;
mod runner;
mod script;

pub use config::RunConfig;

/// Checks the selected fixtures and policy, then imports their chain and runs them unless --check.
/// Unexpected failures and unexpected passes return an error after writing both reports.
pub async fn run(config: RunConfig) -> Result<()> {
    let fixture_tests = config.fixture.join("tests");
    validate_inputs(&fixture_tests)?;
    let fcu_json = fixture_tests.join("headfcu.json");
    let fcu_json =
        fcu_json.to_str().ok_or_else(|| eyre!("fixture forkchoice path must be UTF-8"))?.to_owned();
    let tests = case::discover(&fixture_tests)?;
    let expected = config::expected_failures(
        &reth_fs_util::read_to_string(&config.expected_failures)?,
        &tests.iter().map(|test| test.id.as_str()).collect(),
    )?;
    let tests = tests.into_iter().filter(|test| config.selected(&test.id)).collect::<Vec<_>>();
    if tests.is_empty() {
        return Err(eyre!("fixture selection is empty"))
    }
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
        .with_action(InitializeFromExecutionApis::new().with_fcu_json(fcu_json))
        .with_action(runner::RunRpcCompatTests { config, tests, expected })
        .run::<EthereumNode>()
        .await
}

fn validate_inputs(tests: &Path) -> Result<()> {
    if !fs::symlink_metadata(tests)
        .wrap_err_with(|| format!("cannot inspect {}", tests.display()))?
        .is_dir()
    {
        return Err(eyre!("fixture tests must be a directory, not a symlink"))
    }
    for file in ["genesis.json", "chain.rlp", "headfcu.json"] {
        if !fs::symlink_metadata(tests.join(file))
            .wrap_err_with(|| format!("cannot inspect fixture {file}"))?
            .is_file()
        {
            return Err(eyre!("fixture {file} must be a regular file, not a symlink"))
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    use std::{
        ffi::OsStr,
        os::unix::{ffi::OsStrExt, fs::symlink},
    };

    #[test]
    fn checks_fixture_files_and_unambiguous_ids() {
        let temp = tempfile::tempdir().unwrap();
        let tests = temp.path().join("tests");
        reth_fs_util::create_dir_all(&tests).unwrap();
        for file in ["genesis.json", "chain.rlp", "headfcu.json"] {
            reth_fs_util::write(tests.join(file), "{}").unwrap();
        }
        validate_inputs(&tests).unwrap();
        let conversation = ">> {\"id\":1,\"method\":\"eth_syncing\"}\n<< {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":false}";
        reth_fs_util::create_dir_all(tests.join("eth_syncing")).unwrap();
        reth_fs_util::write(tests.join("eth_syncing/test.io"), conversation).unwrap();
        assert_eq!(case::discover(&tests).unwrap()[0].id, "eth_syncing/test");
        for name in ["bad#id", " bad", "bad "] {
            let path = tests.join(format!("{name}.io"));
            reth_fs_util::write(&path, conversation).unwrap();
            assert_eq!(
                case::discover(&tests).unwrap_err().to_string(),
                format!("invalid fixture ID component {name:?}")
            );
            reth_fs_util::remove_file(path).unwrap();
        }
        #[cfg(unix)]
        {
            for name in ["bad\\id", "bad\nid", "bad\u{fffe}", "bad\u{ffff}"] {
                let path = tests.join(format!("{name}.io"));
                reth_fs_util::write(&path, conversation).unwrap();
                assert_eq!(
                    case::discover(&tests).unwrap_err().to_string(),
                    format!("invalid fixture ID component {name:?}")
                );
                reth_fs_util::remove_file(path).unwrap();
            }
            let path = tests.join(OsStr::from_bytes(b"\xff.io"));
            reth_fs_util::write(&path, conversation).unwrap();
            assert_eq!(
                case::discover(&tests).unwrap_err().to_string(),
                format!("fixture ID is not UTF-8: {}", path.display())
            );
            reth_fs_util::remove_file(path).unwrap();
            let linked = temp.path().join("linked-tests");
            symlink(&tests, &linked).unwrap();
            assert_eq!(
                validate_inputs(&linked).unwrap_err().to_string(),
                "fixture tests must be a directory, not a symlink"
            );
            assert!(case::discover(&linked).unwrap().is_empty());
            for file in ["genesis.json", "chain.rlp", "headfcu.json"] {
                let path = tests.join(file);
                reth_fs_util::remove_file(&path).unwrap();
                symlink(tests.join("eth_syncing/test.io"), &path).unwrap();
                assert_eq!(
                    validate_inputs(&tests).unwrap_err().to_string(),
                    format!("fixture {file} must be a regular file, not a symlink")
                );
                reth_fs_util::remove_file(&path).unwrap();
                reth_fs_util::write(path, "{}").unwrap();
            }
        }
    }
}
