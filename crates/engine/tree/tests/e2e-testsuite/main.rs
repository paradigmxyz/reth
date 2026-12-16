//! E2E test implementations using the e2e test framework for engine tree functionality.

mod fcu_finalized_blocks;

use alloy_rpc_types_engine::{
    CancunPayloadFields, ExecutionData, ExecutionPayloadEnvelopeV3, ExecutionPayloadSidecar,
    PayloadStatusEnum,
};
use eyre::Result;
use futures::future::BoxFuture;
use reth_chainspec::EthereumHardfork;
use reth_concurrency::_async::time::sleep;
use reth_e2e_test_utils::{
    test_chain_spec,
    testsuite::{
        actions::{
            Action, AssertChainTip, BlockReference, CaptureBlock, CompareNodeChainTips, CreateFork,
            ExpectFcuStatus, FinalizeBlock, MakeCanonical, ProduceBlocks, ProduceBlocksLocally,
            ProduceInvalidBlocks, ReorgTo, SelectActiveNode, SendForkchoiceUpdate, SendNewPayloads,
            SetForkBase, UpdateBlockInfo, ValidateCanonicalTag, WaitForSync,
        },
        setup::{NetworkSetup, Setup},
        Environment, TestBuilder,
    },
    transaction::TransactionTestContext,
    wallet::Wallet,
};
use reth_engine_tree::tree::TreeConfig;
use reth_ethereum_engine_primitives::EthEngineTypes;
use reth_node_ethereum::EthereumNode;
use std::time::{Duration, Instant};

/// Waits for in-flight persistence by resubmitting the latest built payload to a node.
#[derive(Debug)]
struct WaitForPersistence {
    node_idx: usize,
}

impl WaitForPersistence {
    const fn new(node_idx: usize) -> Self {
        Self { node_idx }
    }
}

impl Action<EthEngineTypes> for WaitForPersistence {
    fn execute<'a>(
        &'a mut self,
        env: &'a mut Environment<EthEngineTypes>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let node = env
                .node_clients
                .get(self.node_idx)
                .ok_or_else(|| eyre::eyre!("Node index {} out of bounds", self.node_idx))?;
            let engine = node
                .beacon_engine_handle
                .clone()
                .ok_or_else(|| eyre::eyre!("Node {} has no beacon engine handle", self.node_idx))?;
            let state = env.active_node_state()?;
            let envelope: ExecutionPayloadEnvelopeV3 = state
                .latest_payload_envelope
                .clone()
                .ok_or_else(|| eyre::eyre!("No latest payload envelope available"))?;
            let parent_beacon_block_root = state
                .latest_payload_built
                .as_ref()
                .and_then(|attrs| attrs.parent_beacon_block_root)
                .ok_or_else(|| eyre::eyre!("No parent beacon block root available"))?;
            let versioned_hashes = envelope.blobs_bundle.versioned_hashes();
            let payload = ExecutionData::new(
                envelope.execution_payload.into(),
                ExecutionPayloadSidecar::v3(CancunPayloadFields {
                    parent_beacon_block_root,
                    versioned_hashes,
                }),
            );

            let (status, _) = engine.reth_new_payload(payload, true, false).await?;
            eyre::ensure!(
                status.is_valid(),
                "Persistence barrier payload was not valid: {status:?}"
            );
            Ok(())
        })
    }
}

/// Submits a funded transfer to the node that will produce the next shared block.
#[derive(Debug)]
struct SubmitTransfer {
    node_idx: usize,
}

impl SubmitTransfer {
    const fn new(node_idx: usize) -> Self {
        Self { node_idx }
    }
}

impl Action<EthEngineTypes> for SubmitTransfer {
    fn execute<'a>(
        &'a mut self,
        env: &'a mut Environment<EthEngineTypes>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let node = env
                .node_clients
                .get(self.node_idx)
                .ok_or_else(|| eyre::eyre!("Node index {} out of bounds", self.node_idx))?;
            let signer = Wallet::default()
                .with_chain_id(1)
                .wallet_gen()
                .into_iter()
                .next()
                .expect("default wallet has one signer");
            let raw_tx = TransactionTestContext::transfer_tx_bytes_with_nonce(1, signer, 0).await;
            node.send_raw_transaction(raw_tx).await?;
            Ok(())
        })
    }
}

/// Verifies that the masked persistence suffix contains a state-changing transaction.
#[derive(Debug)]
struct AssertBlockHasTransactions {
    node_idx: usize,
    block_number: u64,
}

impl AssertBlockHasTransactions {
    const fn new(node_idx: usize, block_number: u64) -> Self {
        Self { node_idx, block_number }
    }
}

impl Action<EthEngineTypes> for AssertBlockHasTransactions {
    fn execute<'a>(
        &'a mut self,
        env: &'a mut Environment<EthEngineTypes>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let node = env
                .node_clients
                .get(self.node_idx)
                .ok_or_else(|| eyre::eyre!("Node index {} out of bounds", self.node_idx))?;
            let block = node
                .get_block_by_number(alloy_eips::BlockNumberOrTag::Number(self.block_number))
                .await?
                .ok_or_else(|| eyre::eyre!("Block {} not found", self.block_number))?;
            eyre::ensure!(
                !block.transactions.is_empty(),
                "Block {} contains no transactions",
                self.block_number
            );
            Ok(())
        })
    }
}

/// Waits until a node's database holds its canonical chain up to a tagged block and no further.
///
/// The database is read directly rather than through the in-memory canonical state, so this fails
/// if the blocks were never persisted or if a reorged-out branch was left on disk.
#[derive(Debug)]
struct WaitForPersistedChain {
    node_idx: usize,
    tip: String,
    unwound: Vec<String>,
}

impl WaitForPersistedChain {
    /// How long to wait for the tagged block to become the persisted tip.
    const TIMEOUT: Duration = Duration::from_secs(30);

    fn new(node_idx: usize, tip: impl Into<String>) -> Self {
        Self { node_idx, tip: tip.into(), unwound: Vec::new() }
    }

    /// Also requires the tagged block, which was persisted earlier, to be removed from disk.
    fn with_unwound(mut self, tag: impl Into<String>) -> Self {
        self.unwound.push(tag.into());
        self
    }
}

impl Action<EthEngineTypes> for WaitForPersistedChain {
    fn execute<'a>(
        &'a mut self,
        env: &'a mut Environment<EthEngineTypes>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let tagged = |tag: &String| {
                env.block_registry
                    .get(tag)
                    .map(|(block, _)| *block)
                    .ok_or_else(|| eyre::eyre!("Block tag '{tag}' not found in registry"))
            };
            let tip = tagged(&self.tip)?;
            let unwound = self.unwound.iter().map(tagged).collect::<Result<Vec<_>>>()?;
            let node = env
                .node_clients
                .get(self.node_idx)
                .ok_or_else(|| eyre::eyre!("Node index {} out of bounds", self.node_idx))?;

            let start = Instant::now();
            loop {
                let persisted = node.database_provider_ro()?.chain_info()?;
                if persisted.best_number == tip.number && persisted.best_hash == tip.hash {
                    break
                }
                eyre::ensure!(
                    start.elapsed() < Self::TIMEOUT,
                    "Timed out waiting for block {} ({}) to be persisted, database tip is block {} ({})",
                    tip.number,
                    tip.hash,
                    persisted.best_number,
                    persisted.best_hash
                );
                sleep(Duration::from_millis(50)).await;
            }

            let mut canonical = Vec::new();
            for number in 0..=tip.number {
                let block = node
                    .get_block_by_number(alloy_eips::BlockNumberOrTag::Number(number))
                    .await?
                    .ok_or_else(|| eyre::eyre!("Canonical block {number} not found"))?;
                canonical.push(block.header.hash);
            }

            let database = node.database_provider_ro()?;
            let persisted = database.canonical_hashes_range(0, tip.number + 1)?;
            eyre::ensure!(
                persisted == canonical,
                "Persisted chain {persisted:?} does not match canonical chain {canonical:?}"
            );
            // Unwinding must also prune the static file headers above the new tip.
            let last_header = database.last_block_number()?;
            eyre::ensure!(
                last_header == tip.number,
                "Static file headers end at block {last_header}, expected block {}",
                tip.number
            );
            for block in unwound {
                eyre::ensure!(
                    database.block_number(block.hash)?.is_none(),
                    "Block {} ({}) is still persisted",
                    block.number,
                    block.hash
                );
            }
            Ok(())
        })
    }
}

/// Creates the standard setup for engine tree e2e tests.
///
/// Uses the node's default storage mode.
fn default_engine_tree_setup() -> Setup<EthEngineTypes> {
    Setup::default()
        .with_chain_spec(test_chain_spec(EthereumHardfork::Cancun))
        .with_network(NetworkSetup::single_node())
        .with_tree_config(TreeConfig::default().with_has_enough_parallelism(true))
}

/// Creates a v1 storage mode setup that persists every canonical block.
///
/// v1 mode keeps all data in MDBX, using plain state tables and plain-key changesets and history.
///
/// With a persistence threshold and memory block buffer target of zero and no state masking, the
/// engine persists every canonical block up to the head together with its state and trie updates,
/// so even short chains exercise the storage writes and unwinds instead of staying in memory.
fn v1_engine_tree_setup() -> Setup<EthEngineTypes> {
    default_engine_tree_setup().with_storage_v2(false).with_tree_config(
        TreeConfig::default()
            .with_num_state_masking_blocks(0)
            .with_persistence_threshold(0)
            .with_memory_block_buffer_target(0)
            .with_has_enough_parallelism(true),
    )
}

/// Creates a v2 storage mode setup that persists every canonical block.
///
/// v2 mode uses keccak256-hashed slot keys in static file changesets and rocksdb history
/// instead of plain keys in MDBX.
fn v2_engine_tree_setup() -> Setup<EthEngineTypes> {
    v1_engine_tree_setup().with_storage_v2(true)
}

/// Test that verifies forkchoice update and canonical chain insertion in v1 storage mode.
///
/// Every canonical block is persisted, exercising `save_blocks` with plain-key changesets and
/// history indices in MDBX.
#[reth_concurrency::test]
async fn test_engine_tree_fcu_canon_chain_insertion_v1_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(v1_engine_tree_setup())
        // produce one block
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        // make it canonical via forkchoice update
        .with_action(MakeCanonical::new())
        // extend with 3 more blocks
        .with_action(ProduceBlocks::<EthEngineTypes>::new(3))
        // make the latest block canonical
        .with_action(MakeCanonical::new())
        .with_action(CaptureBlock::new("canonical_tip"))
        // every canonical block reaches disk.
        .with_action(WaitForPersistedChain::new(0, "canonical_tip"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Test that verifies forkchoice update with a reorg where all blocks are already available, in
/// v1 storage mode.
///
/// The main chain is persisted before the fork becomes canonical, so the reorg unwinds the
/// persisted main chain blocks above the fork base and persists the fork instead.
#[reth_concurrency::test]
async fn test_engine_tree_fcu_reorg_with_all_blocks_v1_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(v1_engine_tree_setup())
        // create a main chain with 5 blocks (blocks 1-5).
        .with_action(ProduceBlocks::<EthEngineTypes>::new(2))
        .with_action(CaptureBlock::new("fork_base"))
        .with_action(ProduceBlocks::<EthEngineTypes>::new(3))
        .with_action(CaptureBlock::new("main_tip"))
        .with_action(MakeCanonical::new())
        // the main chain blocks above the fork base reach disk before the reorg.
        .with_action(WaitForPersistedChain::new(0, "main_tip"))
        // block production finalizes the produced blocks, so re-establish finality at the fork
        // base: building below the finalized block is rejected as a too deep reorg
        .with_action(
            FinalizeBlock::<EthEngineTypes>::new(BlockReference::Tag("fork_base".to_string()))
                .with_head(BlockReference::Tag("main_tip".to_string())),
        )
        // create a fork from block 2 with 3 additional blocks. Building on the first fork block
        // makes it canonical, which unwinds the persisted main chain blocks above the fork base.
        .with_action(CreateFork::<EthEngineTypes>::new_from_tag("fork_base", 3))
        .with_action(CaptureBlock::new("fork_tip"))
        // perform FCU to the fork tip - this should make the fork canonical
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("fork_tip"))
        // the fork replaces the unwound main chain blocks on disk.
        .with_action(WaitForPersistedChain::new(0, "fork_tip").with_unwound("main_tip"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Test that verifies valid forks with an older canonical head.
///
/// This test creates two competing fork chains starting from a common ancestor,
/// then switches between them using forkchoice updates, verifying that the engine
/// correctly handles chains where the canonical head is older than fork tips.
#[reth_concurrency::test]
async fn test_engine_tree_valid_forks_with_older_canonical_head_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(default_engine_tree_setup())
        // create base chain with 1 block (this will be our old head)
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        .with_action(CaptureBlock::new("old_head"))
        .with_action(MakeCanonical::new())
        // extend base chain with 5 more blocks to establish a fork point
        .with_action(ProduceBlocks::<EthEngineTypes>::new(5))
        .with_action(CaptureBlock::new("fork_point"))
        .with_action(MakeCanonical::new())
        // block production finalizes the produced blocks, so re-establish finality at the old
        // head: an FCU below the finalized block is rejected as a too deep reorg.
        .with_action(
            FinalizeBlock::<EthEngineTypes>::new(BlockReference::Tag("old_head".to_string()))
                .with_head(BlockReference::Tag("fork_point".to_string())),
        )
        // send an FCU back to the old head to simulate a CL with an older view of the canonical
        // head. The old head is a canonical ancestor, so the engine accepts the FCU without
        // unwinding the canonical chain.
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("old_head"))
        // create first competing chain (chain A) from fork point with 10 blocks
        .with_action(CreateFork::<EthEngineTypes>::new_from_tag("fork_point", 10))
        .with_action(CaptureBlock::new("chain_a_tip"))
        // producing chain A finalized its blocks, so re-establish finality at the fork point
        // before building below it again
        .with_action(
            FinalizeBlock::<EthEngineTypes>::new(BlockReference::Tag("fork_point".to_string()))
                .with_head(BlockReference::Tag("chain_a_tip".to_string())),
        )
        // create second competing chain (chain B) from same fork point with 10 blocks
        .with_action(CreateFork::<EthEngineTypes>::new_from_tag("fork_point", 10))
        .with_action(CaptureBlock::new("chain_b_tip"))
        // switch to chain B via forkchoice update - this should become canonical
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("chain_b_tip"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Test that verifies valid and invalid forks with an older canonical head.
#[reth_concurrency::test]
async fn test_engine_tree_valid_and_invalid_forks_with_older_canonical_head_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(default_engine_tree_setup())
        // create base chain with 1 block (old head)
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        .with_action(CaptureBlock::new("old_head"))
        .with_action(MakeCanonical::new())
        // extend base chain with 5 more blocks to establish fork point
        .with_action(ProduceBlocks::<EthEngineTypes>::new(5))
        .with_action(CaptureBlock::new("fork_point"))
        .with_action(MakeCanonical::new())
        // block production finalizes the produced blocks, so re-establish finality at the old
        // head: an FCU below the finalized block is rejected as a too deep reorg.
        .with_action(
            FinalizeBlock::<EthEngineTypes>::new(BlockReference::Tag("old_head".to_string()))
                .with_head(BlockReference::Tag("fork_point".to_string())),
        )
        // send an FCU back to the old head to simulate a CL with an older view of the canonical
        // head. The old head is a canonical ancestor, so the engine accepts the FCU without
        // unwinding the canonical chain.
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("old_head"))
        // create chain B (the valid chain) from fork point with 10 blocks
        .with_action(CreateFork::<EthEngineTypes>::new_from_tag("fork_point", 10))
        .with_action(CaptureBlock::new("chain_b_tip"))
        // make chain B canonical via FCU - this becomes the valid chain
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("chain_b_tip"))
        // producing chain B finalized its blocks, so re-establish finality at the fork point
        // before the FCU back to it and building below chain B again.
        .with_action(
            FinalizeBlock::<EthEngineTypes>::new(BlockReference::Tag("fork_point".to_string()))
                .with_head(BlockReference::Tag("chain_b_tip".to_string())),
        )
        // create chain A (competing chain) from the fork point. The fork point is a canonical
        // ancestor of chain B, so the FCU to it is accepted without unwinding chain B. First
        // produce valid blocks, then test invalid scenario.
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("fork_point"))
        .with_action(ProduceBlocks::<EthEngineTypes>::new(10))
        .with_action(CaptureBlock::new("chain_a_tip"))
        // test that FCU to chain A tip returns VALID status (it's a valid competing chain)
        .with_action(ExpectFcuStatus::valid("chain_a_tip"))
        // attempt to produce invalid blocks (which should be rejected)
        .with_action(ProduceInvalidBlocks::<EthEngineTypes>::with_invalid_at(3, 2))
        // the invalid block is rejected and the chain remains on the last valid block built on
        // chain A: the fork point at 6, ten chain A blocks and two valid blocks on top. Chain B
        // was reorged out when chain A became canonical and its blocks were finalized.
        .with_action(UpdateBlockInfo::default())
        .with_action(AssertChainTip::new(18));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Test that verifies engine tree behavior when handling invalid blocks.
/// This test demonstrates that invalid blocks are correctly rejected and that
/// attempts to build on top of them fail appropriately.
#[reth_concurrency::test]
async fn test_engine_tree_reorg_with_missing_ancestor_expecting_valid_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(default_engine_tree_setup())
        // build main chain (blocks 1-6)
        .with_action(ProduceBlocks::<EthEngineTypes>::new(6))
        .with_action(MakeCanonical::new())
        .with_action(CaptureBlock::new("main_chain_tip"))
        // create a valid fork first
        .with_action(CreateFork::<EthEngineTypes>::new_from_tag("main_chain_tip", 5))
        .with_action(CaptureBlock::new("valid_fork_tip"))
        // FCU to the valid fork should work
        .with_action(ExpectFcuStatus::valid("valid_fork_tip"));

    test.run::<EthereumNode>().await?;

    // attempting to build invalid chains fails properly
    let invalid_test = TestBuilder::new()
        .with_setup(default_engine_tree_setup())
        .with_action(ProduceBlocks::<EthEngineTypes>::new(3))
        .with_action(MakeCanonical::new())
        // This should fail when trying to build subsequent blocks on the invalid block
        .with_action(ProduceInvalidBlocks::<EthEngineTypes>::with_invalid_at(2, 0));

    assert!(invalid_test.run::<EthereumNode>().await.is_err());

    Ok(())
}

/// Test that verifies buffered blocks are eventually connected when sent in reverse order.
#[reth_concurrency::test]
async fn test_engine_tree_buffered_blocks_are_eventually_connected_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(
            Setup::default()
                .with_chain_spec(test_chain_spec(EthereumHardfork::Cancun))
                .with_network(NetworkSetup::multi_node_unconnected(2)) // Need 2 disconnected nodes
                .with_tree_config(TreeConfig::default().with_has_enough_parallelism(true)),
        )
        // node 0 produces blocks 1 and 2 locally without broadcasting
        .with_action(SelectActiveNode::new(0))
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(2))
        // make the blocks canonical on node 0 so they're available via RPC
        .with_action(MakeCanonical::with_active_node())
        // send blocks in reverse order (2, then 1) from node 0 to node 1
        .with_action(
            SendNewPayloads::<EthEngineTypes>::new()
                .with_target_node(1)
                .with_source_node(0)
                .with_start_block(1)
                .with_total_blocks(2)
                .in_reverse_order(),
        )
        // update node 1's view to recognize the new blocks
        .with_action(SelectActiveNode::new(1))
        // get the latest block from node 1's RPC and update environment
        .with_action(UpdateBlockInfo::default())
        // make block 2 canonical on node 1 with a forkchoice update
        .with_action(MakeCanonical::with_active_node())
        // verify both nodes eventually have the same chain tip
        .with_action(CompareNodeChainTips::expect_same(0, 1));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Test that verifies forkchoice updates can extend the canonical chain progressively in v1
/// storage mode.
///
/// This test creates a longer chain of blocks, then uses forkchoice updates to make
/// different parts of the chain canonical in sequence, verifying that FCU properly
/// advances the canonical head when all blocks are already available. Every canonical block
/// is persisted as the head advances.
#[reth_concurrency::test]
async fn test_engine_tree_fcu_extends_canon_chain_v1_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(v1_engine_tree_setup())
        // create and make canonical a base chain with 1 block
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        .with_action(MakeCanonical::new())
        // extend the chain with 10 more blocks (blocks 2-11). Building each block makes its
        // parent canonical, so the canonical head is block 10.
        .with_action(ProduceBlocks::<EthEngineTypes>::new(10))
        // capture the chain tip (block 11) as the target.
        .with_action(CaptureBlock::new("target_block"))
        // extend the canonical chain to the target via FCU.
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("target_block"))
        // repeat the FCU to the chain tip, which is already canonical.
        .with_action(MakeCanonical::new())
        // every canonical block reaches disk.
        .with_action(WaitForPersistedChain::new(0, "target_block"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Test that verifies live sync transition where a long chain eventually becomes canonical.
///
/// This test simulates a scenario where:
/// 1. Both nodes start with the same short base chain
/// 2. Node 0 builds a long chain locally (no broadcast, becomes its canonical tip)
/// 3. Node 1 still has only the short base chain as its canonical tip
/// 4. Node 1 receives FCU pointing to Node 0's long chain tip and must sync
/// 5. Both nodes end up with the same canonical chain through real P2P sync
#[reth_concurrency::test]
async fn test_engine_tree_live_sync_transition_eventually_canonical_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    const MIN_BLOCKS_FOR_PIPELINE_RUN: u64 = 32; // EPOCH_SLOTS from alloy-eips

    let test = TestBuilder::new()
        .with_setup(
            Setup::default()
                .with_chain_spec(test_chain_spec(EthereumHardfork::Cancun))
                .with_network(NetworkSetup::multi_node(2)) // Two connected nodes
                .with_tree_config(TreeConfig::default().with_has_enough_parallelism(true)),
        )
        // Both nodes start with the same base chain (1 block)
        .with_action(SelectActiveNode::new(0))
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        .with_action(MakeCanonical::new()) // Both nodes have the same base chain
        .with_action(CaptureBlock::new("base_chain_tip"))
        // Node 0: Build a much longer chain but don't broadcast it yet
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(MIN_BLOCKS_FOR_PIPELINE_RUN + 10))
        .with_action(MakeCanonical::with_active_node()) // Only make it canonical on Node 0
        .with_action(CaptureBlock::new("long_chain_tip"))
        // Verify Node 0's canonical tip is the long chain tip
        .with_action(ValidateCanonicalTag::new("long_chain_tip"))
        // Verify Node 1's canonical tip is still behind Node 0. `ValidateCanonicalTag` cannot
        // be used here: it sends an FCU to node 0, for which the base chain tip is a canonical
        // ancestor below its finalized block, which is rejected as a too deep reorg.
        .with_action(SelectActiveNode::new(1))
        .with_action(CompareNodeChainTips::expect_different(0, 1))
        // Node 1: Send FCU pointing to Node 0's long chain tip
        // This should trigger Node 1 to sync the missing blocks from Node 0
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("long_chain_tip"))
        // Wait for Node 1 to sync with Node 0
        .with_action(WaitForSync::new(0, 1).with_timeout(60))
        // Verify both nodes end up with the same canonical chain
        .with_action(CompareNodeChainTips::expect_same(0, 1));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Verifies that pipeline sync starts only after masked state/trie updates reach the persisted
/// block frontier.
#[reth_concurrency::test]
async fn test_engine_tree_pipeline_sync_catches_up_masked_state_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    const PERSISTENCE_THRESHOLD: u64 = 4;
    const MEMORY_BLOCK_BUFFER_TARGET: u64 = 1;
    const NUM_STATE_MASKING_BLOCKS: u64 = 2;
    const MASKED_TRANSACTION_BLOCK: u64 = 3;
    const SHARED_BLOCKS: u64 = 5;
    const MIN_BLOCKS_FOR_PIPELINE_RUN: u64 = 32; // EPOCH_SLOTS from alloy-eips
    const BLOCKS_AFTER_FINALIZED: u64 = 5;

    let test = TestBuilder::new()
        .with_setup(
            Setup::default()
                .with_chain_spec(test_chain_spec(EthereumHardfork::Cancun))
                .with_network(NetworkSetup::multi_node(2))
                .with_storage_v2(true)
                .with_tree_config(
                    TreeConfig::default()
                        .with_num_state_masking_blocks(0)
                        .with_persistence_threshold(PERSISTENCE_THRESHOLD)
                        .with_memory_block_buffer_target(MEMORY_BLOCK_BUFFER_TARGET)
                        .with_num_state_masking_blocks(NUM_STATE_MASKING_BLOCKS)
                        .with_has_enough_parallelism(true),
                ),
        )
        // Put a state transition in block 3, then canonicalize five shared blocks. This starts a
        // persistence cycle on node 1 with block data through block 4 but state/trie updates only
        // through block 2, leaving the transaction's state changes in the masked suffix.
        .with_action(ProduceBlocks::<EthEngineTypes>::new(MASKED_TRANSACTION_BLOCK - 1))
        .with_action(SubmitTransfer::new(1))
        .with_action(ProduceBlocks::<EthEngineTypes>::new(
            SHARED_BLOCKS - (MASKED_TRANSACTION_BLOCK - 1),
        ))
        .with_action(MakeCanonical::new())
        .with_action(AssertBlockHasTransactions::new(1, MASKED_TRANSACTION_BLOCK))
        .with_action(WaitForPersistence::new(1))
        // Node 0 privately extends the shared chain. The finalized target is strictly more than
        // EPOCH_SLOTS ahead of node 1, so receiving it triggers pipeline sync.
        .with_action(SelectActiveNode::new(0))
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(MIN_BLOCKS_FOR_PIPELINE_RUN + 1))
        .with_action(MakeCanonical::with_active_node())
        .with_action(CaptureBlock::new("finalized_target"))
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(BLOCKS_AFTER_FINALIZED))
        .with_action(MakeCanonical::with_active_node())
        .with_action(CaptureBlock::new("source_head"))
        .with_action(SelectActiveNode::new(1))
        .with_action(CompareNodeChainTips::expect_different(0, 1))
        .with_action(
            SendForkchoiceUpdate::<EthEngineTypes>::new(
                BlockReference::Tag("finalized_target".into()),
                BlockReference::Tag("source_head".into()),
                BlockReference::Tag("source_head".into()),
            )
            .with_expected_status(PayloadStatusEnum::Syncing)
            .with_node_idx(1),
        )
        .with_action(WaitForSync::new(0, 1).with_timeout(60))
        .with_action(CompareNodeChainTips::expect_same(0, 1));

    test.run::<EthereumNode>().await?;

    Ok(())
}

// ==================== v2 storage mode variants ====================

/// v2 variant: Verifies forkchoice update and canonical chain insertion in v2 storage mode.
///
/// Every canonical block is persisted, exercising `save_blocks` with hashed-key changesets in
/// static files and history indices in rocksdb.
#[reth_concurrency::test]
async fn test_engine_tree_fcu_canon_chain_insertion_v2_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(v2_engine_tree_setup())
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        .with_action(MakeCanonical::new())
        .with_action(ProduceBlocks::<EthEngineTypes>::new(3))
        .with_action(MakeCanonical::new())
        .with_action(CaptureBlock::new("canonical_tip"))
        .with_action(WaitForPersistedChain::new(0, "canonical_tip"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// v2 variant: Verifies forkchoice update with a reorg where all blocks are already available.
///
/// The reorg unwinds the persisted main chain blocks above the fork base from the hashed-key
/// static file changesets and rocksdb history indices, then persists the fork instead.
#[reth_concurrency::test]
async fn test_engine_tree_fcu_reorg_with_all_blocks_v2_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(v2_engine_tree_setup())
        .with_action(ProduceBlocks::<EthEngineTypes>::new(2))
        .with_action(CaptureBlock::new("fork_base"))
        .with_action(ProduceBlocks::<EthEngineTypes>::new(3))
        .with_action(CaptureBlock::new("main_tip"))
        .with_action(MakeCanonical::new())
        .with_action(WaitForPersistedChain::new(0, "main_tip"))
        // block production finalizes the produced blocks, so re-establish finality at the fork
        // base: building below the finalized block is rejected as a too deep reorg
        .with_action(
            FinalizeBlock::<EthEngineTypes>::new(BlockReference::Tag("fork_base".to_string()))
                .with_head(BlockReference::Tag("main_tip".to_string())),
        )
        .with_action(CreateFork::<EthEngineTypes>::new_from_tag("fork_base", 3))
        .with_action(CaptureBlock::new("fork_tip"))
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("fork_tip"))
        .with_action(WaitForPersistedChain::new(0, "fork_tip").with_unwound("main_tip"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// v2 variant: Verifies progressive canonical chain extension in v2 storage mode.
///
/// Every canonical block is persisted as the head advances.
#[reth_concurrency::test]
async fn test_engine_tree_fcu_extends_canon_chain_v2_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    let test = TestBuilder::new()
        .with_setup(v2_engine_tree_setup())
        .with_action(ProduceBlocks::<EthEngineTypes>::new(1))
        .with_action(MakeCanonical::new())
        .with_action(ProduceBlocks::<EthEngineTypes>::new(10))
        .with_action(CaptureBlock::new("target_block"))
        .with_action(ReorgTo::<EthEngineTypes>::new_from_tag("target_block"))
        .with_action(MakeCanonical::new())
        .with_action(WaitForPersistedChain::new(0, "target_block"));

    test.run::<EthereumNode>().await?;

    Ok(())
}

/// Number of blocks whose state and trie updates the database masks in the masked variant.
const DISK_REORG_STATE_MASKING_BLOCKS: u64 = 2;

/// Creates a 2-node setup for disk-level reorg testing.
///
/// Uses unconnected nodes so fork blocks can be produced independently on Node 1 and then
/// sent to Node 0 via newPayload only (no FCU), keeping Node 0's persisted chain intact
/// until the final forkchoice update triggers `find_disk_reorg`.
///
/// Persistence starts once more than 7 canonical blocks are held in memory. Without a memory
/// block buffer, each cycle persists up to the canonical head, so the persisted ranges only depend
/// on the chain lengths and not on how fast persistence keeps up with block production.
///
/// With `num_state_masking_blocks` set, each cycle leaves the state trie that many blocks below
/// the database tip.
fn disk_reorg_setup(storage_v2: bool, num_state_masking_blocks: u64) -> Setup<EthEngineTypes> {
    Setup::default()
        .with_chain_spec(test_chain_spec(EthereumHardfork::Cancun))
        .with_network(NetworkSetup::multi_node_unconnected(2))
        .with_storage_v2(storage_v2)
        .with_tree_config(
            TreeConfig::default()
                .with_num_state_masking_blocks(0)
                .with_persistence_threshold(7)
                .with_memory_block_buffer_target(0)
                .with_num_state_masking_blocks(num_state_masking_blocks)
                .with_has_enough_parallelism(true),
        )
}

/// Builds a disk-level reorg test scenario.
///
/// 1. Both nodes receive 3 shared blocks
/// 2. Node 0 extends to 8 blocks locally, which persists blocks 1-8 to its disk
/// 3. Node 1 builds an 8-block fork from block 3 (its canonical head)
/// 4. Fork blocks are sent to Node 0 via newPayload (no FCU, old chain stays on disk)
/// 5. FCU to the fork tip on Node 0 makes `find_disk_reorg` detect the persisted main chain blocks
///    4-8, so `RemoveBlocksAbove(3)` unwinds them
/// 6. Node 0 then persists fork blocks 4-11
fn disk_reorg_test(storage_v2: bool, num_state_masking_blocks: u64) -> TestBuilder<EthEngineTypes> {
    TestBuilder::new()
        .with_setup(disk_reorg_setup(storage_v2, num_state_masking_blocks))
        .with_action(SelectActiveNode::new(0))
        .with_action(ProduceBlocks::<EthEngineTypes>::new(3))
        .with_action(MakeCanonical::new())
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(5))
        .with_action(MakeCanonical::with_active_node())
        .with_action(CaptureBlock::new("main_tip"))
        // the 8th in-memory canonical block triggers persistence of the whole main chain.
        .with_action(WaitForPersistedChain::new(0, "main_tip"))
        .with_action(SelectActiveNode::new(1))
        .with_action(SetForkBase::new(3))
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(8))
        .with_action(MakeCanonical::with_active_node())
        .with_action(CaptureBlock::new("fork_tip"))
        .with_action(
            SendNewPayloads::<EthEngineTypes>::new()
                .with_source_node(1)
                .with_target_node(0)
                .with_start_block(4)
                .with_total_blocks(8),
        )
        .with_action(
            SendForkchoiceUpdate::<EthEngineTypes>::new(
                BlockReference::Tag("fork_tip".into()),
                BlockReference::Tag("fork_tip".into()),
                BlockReference::Tag("fork_tip".into()),
            )
            .with_expected_status(PayloadStatusEnum::Valid)
            .with_node_idx(0),
        )
        // the persisted main chain above the fork base is unwound and the 8 fork blocks, which
        // exceed the persistence threshold, replace it on disk.
        .with_action(WaitForPersistedChain::new(0, "fork_tip").with_unwound("main_tip"))
}

/// Verifies disk-level reorg in v1 (plain key) storage mode.
///
/// Confirms `find_disk_reorg()` detects persisted blocks on the wrong fork and calls
/// `RemoveBlocksAbove` to truncate them from disk, then persists the new canonical fork.
#[reth_concurrency::test]
async fn test_engine_tree_disk_reorg_v1_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();
    disk_reorg_test(false, 0).run::<EthereumNode>().await?;
    Ok(())
}

/// v2 variant: Verifies disk-level reorg in v2 storage mode.
///
/// Same scenario as v1 but with hashed changeset keys in static files and rocksdb history.
/// Exercises `find_disk_reorg()` → `RemoveBlocksAbove` with v2 hashed key format.
#[reth_concurrency::test]
async fn test_engine_tree_disk_reorg_v2_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();
    disk_reorg_test(true, 0).run::<EthereumNode>().await?;
    Ok(())
}

/// Verifies a disk-level reorg while the database's state trie is partial.
///
/// The masked blocks - the ones between the state trie frontier and the database tip - only
/// exist in memory, and they sit on the branch the unwind is about to remove rather than on the
/// new canonical chain. The unwind therefore has to complete the trie at Finish from the chain of
/// the persisted tip, which is no longer canonical, before the fork can be persisted.
///
/// Extending the fork afterwards validates every new payload against the unwound database, whose
/// state trie is masked again, and persists the extension on top of it.
#[reth_concurrency::test]
async fn test_engine_tree_disk_reorg_with_masked_state_trie_e2e() -> Result<()> {
    reth_tracing::init_test_tracing();

    disk_reorg_test(false, DISK_REORG_STATE_MASKING_BLOCKS)
        // Node 1 extends the fork tip at block 11 by 8 blocks, which Node 0 must all accept as
        // valid on top of the unwound database.
        .with_action(SelectActiveNode::new(1))
        .with_action(ProduceBlocksLocally::<EthEngineTypes>::new(8))
        .with_action(MakeCanonical::with_active_node())
        .with_action(CaptureBlock::new("extended_fork_tip"))
        .with_action(
            SendNewPayloads::<EthEngineTypes>::new()
                .with_source_node(1)
                .with_target_node(0)
                .with_start_block(12)
                .with_total_blocks(8),
        )
        .with_action(
            SendForkchoiceUpdate::<EthEngineTypes>::new(
                BlockReference::Tag("extended_fork_tip".into()),
                BlockReference::Tag("extended_fork_tip".into()),
                BlockReference::Tag("extended_fork_tip".into()),
            )
            .with_expected_status(PayloadStatusEnum::Valid)
            .with_node_idx(0),
        )
        // the in-memory canonical chain now exceeds the persistence threshold again, so the
        // extension is persisted after the unwound fork.
        .with_action(WaitForPersistedChain::new(0, "extended_fork_tip"))
        .run::<EthereumNode>()
        .await?;

    Ok(())
}
