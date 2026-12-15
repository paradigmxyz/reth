//! Interrupts the production strict import loop with block 3 still uncommitted.

use alloy_primitives::B256;
use clap::Parser;
use reth_chainspec::ChainSpec;
use reth_cli_commands::{
    common::{AccessRights, EnvironmentArgs},
    import_core::{import_blocks_from_file, ImportConfig},
};
use reth_consensus::{Consensus, ConsensusError, FullConsensus, HeaderValidator, ReceiptRootBloom};
use reth_ethereum_cli::chainspec::EthereumChainSpecParser;
use reth_ethereum_primitives::{Block, BlockBody, EthPrimitives, Receipt};
use reth_node_ethereum::{consensus::EthBeaconConsensus, EthEvmConfig, EthereumNode};
use reth_primitives_traits::{NodePrimitives, RecoveredBlock, SealedBlock, SealedHeader};
use reth_provider::BlockExecutionResult;
use reth_tasks::Runtime;
use std::{
    io::{self, BufRead, BufReader, Read},
    path::Path,
    process::{Command, Stdio},
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

pub(super) const CHILD_DATADIR: &str = "RETH_TEST_STRICT_IMPORT_CRASH_DATADIR";
const READY: &str = "block 3 awaiting interruption";

pub(super) fn kill_at_checkpoint(dir: &Path) {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "import_strict_resumes_after_process_kill", "--nocapture"])
        .env(CHILD_DATADIR, dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let ready = stdout.lines().any(|line| line.is_ok_and(|line| line.ends_with(READY)));
        let _ = tx.send(ready);
    });
    let ready = rx.recv_timeout(Duration::from_secs(30));
    let killed = child.kill();
    let status = child.wait().unwrap();
    assert_eq!(ready, Ok(true), "import never reached block 3");
    killed.unwrap();
    assert!(!status.success());
}

pub(super) fn run_until_interruption(dir: &Path, genesis: &Path) {
    let args = EnvironmentArgs::<EthereumChainSpecParser>::parse_from([
        "import",
        "--datadir",
        dir.to_str().unwrap(),
        "--chain",
        genesis.to_str().unwrap(),
        "--db.growth-step=2MB",
    ]);
    let runtime = Runtime::test();
    runtime.handle().block_on(async {
        let env = args.init::<EthereumNode>(AccessRights::RW, runtime.clone()).unwrap();
        import_blocks_from_file(
            &dir.join("blocks.rlp"),
            ImportConfig { fail_on_invalid_block: true, ..Default::default() },
            env.provider_factory,
            &env.config,
            EthEvmConfig::new(args.chain.clone()),
            Arc::new(CrashConsensus(EthBeaconConsensus::new(args.chain))),
            runtime.clone(),
        )
        .await
        .unwrap();
    });
}

#[derive(Debug)]
struct CrashConsensus(EthBeaconConsensus<ChainSpec>);

type Header = <EthPrimitives as NodePrimitives>::BlockHeader;

impl HeaderValidator<Header> for CrashConsensus {
    fn validate_header(&self, header: &SealedHeader<Header>) -> Result<(), ConsensusError> {
        self.0.validate_header(header)
    }

    fn validate_header_against_parent(
        &self,
        header: &SealedHeader<Header>,
        parent: &SealedHeader<Header>,
    ) -> Result<(), ConsensusError> {
        self.0.validate_header_against_parent(header, parent)
    }
}

impl Consensus<Block> for CrashConsensus {
    fn validate_body_against_header(
        &self,
        body: &BlockBody,
        header: &SealedHeader<Header>,
    ) -> Result<(), ConsensusError> {
        Consensus::<Block>::validate_body_against_header(&self.0, body, header)
    }

    fn validate_block_pre_execution(
        &self,
        block: &SealedBlock<Block>,
    ) -> Result<(), ConsensusError> {
        self.0.validate_block_pre_execution(block)
    }
}

impl FullConsensus<EthPrimitives> for CrashConsensus {
    fn validate_block_post_execution(
        &self,
        block: &RecoveredBlock<Block>,
        result: &BlockExecutionResult<Receipt>,
        receipt_root_bloom: Option<ReceiptRootBloom>,
        block_access_list_hash: Option<B256>,
    ) -> Result<(), ConsensusError> {
        FullConsensus::<EthPrimitives>::validate_block_post_execution(
            &self.0,
            block,
            result,
            receipt_root_bloom,
            block_access_list_hash,
        )?;
        if block.number == 3 {
            println!("{READY}");
            io::stdin().read_to_end(&mut Vec::new()).unwrap();
            panic!("parent closed stdin before killing the importer");
        }
        Ok(())
    }
}
