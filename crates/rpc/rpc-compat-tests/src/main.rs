//! Runs Execution APIs fixtures against an embedded Reth node.

use clap::Parser;
use eyre::Result;
use reth_rpc_compat_tests::RunConfig;

#[derive(Debug, Parser)]
#[command(about = "Run Execution APIs compatibility fixtures against embedded Reth")]
struct Args {
    #[command(flatten)]
    config: RunConfig,
}

#[tokio::main]
async fn main() -> Result<()> {
    reth_tracing::init_test_tracing();
    reth_rpc_compat_tests::run(Args::parse().config).await
}
