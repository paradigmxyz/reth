//! Utilities for running e2e tests against a node or a network of nodes.

use crate::{
    testsuite::actions::{Action, ActionBox},
    NodeBuilderHelper,
};
use alloy_primitives::{Bytes, B256};
use eyre::Result;
use reth_node_api::{EngineTypes, PayloadAttrTy, PayloadTypes};
use reth_payload_builder::{PayloadBuilderHandle, PayloadId};
use std::{collections::HashMap, marker::PhantomData};
pub mod actions;
pub mod setup;
use crate::testsuite::setup::Setup;
use alloy_provider::{Provider, ProviderBuilder};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_engine::{ForkchoiceState, PayloadAttributes};
use reth_chainspec::ChainSpec;
use reth_engine_primitives::ConsensusEngineHandle;
use reth_provider::{BlockNumReader, ProviderResult};
use reth_rpc_builder::auth::AuthServerHandle;
use std::sync::Arc;
use url::Url;

/// Client handles for both regular RPC and Engine API endpoints
#[derive(Clone)]
pub struct NodeClient<Payload>
where
    Payload: PayloadTypes,
{
    /// Regular JSON-RPC client
    pub rpc: RpcClient,
    /// Engine API client
    pub engine: AuthServerHandle,
    /// Beacon consensus engine handle for direct interaction with the consensus engine
    pub beacon_engine_handle: Option<ConsensusEngineHandle<Payload>>,
    /// Local payload builder used to wait for an in-progress build before requesting it over RPC.
    pub(crate) payload_builder: Option<PayloadBuilderHandle<Payload>>,
    /// URL used for raw JSON-RPC HTTP requests.
    rpc_url: Url,
    /// Alloy provider for interacting with the node
    provider: Arc<dyn Provider + Send + Sync>,
    /// Opens read-only views of the node's database, if the node runs in-process.
    pub(crate) database: Option<DatabaseOpener>,
}

impl<Payload> NodeClient<Payload>
where
    Payload: PayloadTypes,
{
    /// Instantiates a new [`NodeClient`] with the given handles and RPC URL
    pub fn new(rpc: RpcClient, engine: AuthServerHandle, url: Url) -> Self {
        let provider = Arc::new(ProviderBuilder::new().connect_http(url.clone()))
            as Arc<dyn Provider + Send + Sync>;
        Self {
            rpc,
            engine,
            beacon_engine_handle: None,
            payload_builder: None,
            rpc_url: url,
            provider,
            database: None,
        }
    }

    /// Instantiates a new [`NodeClient`] with the given handles, RPC URL, and beacon engine handle
    pub fn new_with_beacon_engine(
        rpc: RpcClient,
        engine: AuthServerHandle,
        url: Url,
        beacon_engine_handle: ConsensusEngineHandle<Payload>,
    ) -> Self {
        let provider = Arc::new(ProviderBuilder::new().connect_http(url.clone()))
            as Arc<dyn Provider + Send + Sync>;
        Self {
            rpc,
            engine,
            beacon_engine_handle: Some(beacon_engine_handle),
            payload_builder: None,
            rpc_url: url,
            provider,
            database: None,
        }
    }

    /// Get a block by number using the alloy provider
    pub async fn get_block_by_number(
        &self,
        number: alloy_eips::BlockNumberOrTag,
    ) -> Result<Option<alloy_rpc_types_eth::Block>> {
        self.provider
            .get_block_by_number(number)
            .await
            .map_err(|e| eyre::eyre!("Failed to get block by number: {}", e))
    }

    /// Submit a raw transaction using the alloy provider.
    pub async fn send_raw_transaction(&self, raw_tx: Bytes) -> Result<B256> {
        let pending = self
            .provider
            .send_raw_transaction(&raw_tx)
            .await
            .map_err(|e| eyre::eyre!("Failed to send raw transaction: {}", e))?;
        Ok(*pending.tx_hash())
    }

    /// Check if the node is ready by attempting to get the latest block
    pub async fn is_ready(&self) -> bool {
        self.get_block_by_number(alloy_eips::BlockNumberOrTag::Latest).await.is_ok()
    }

    /// Opens a read-only view of the node's database.
    ///
    /// Unlike the RPC endpoints, the view only contains blocks that were persisted to disk, not
    /// canonical blocks that the engine still holds in memory.
    pub fn database_provider_ro(&self) -> Result<Box<dyn BlockNumReader>> {
        let open =
            self.database.as_ref().ok_or_else(|| eyre::eyre!("Node database is not accessible"))?;
        Ok(open()?)
    }

    /// Returns the HTTP endpoint for requests that must preserve their original JSON encoding.
    pub const fn rpc_url(&self) -> &Url {
        &self.rpc_url
    }
}

impl<Payload> std::fmt::Debug for NodeClient<Payload>
where
    Payload: PayloadTypes,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeClient")
            .field("rpc", &self.rpc)
            .field("engine", &self.engine)
            .field("beacon_engine_handle", &self.beacon_engine_handle.is_some())
            .field("provider", &"<Provider>")
            .field("database", &self.database.is_some())
            .finish()
    }
}

/// Opens a read-only view of a node's database.
pub(crate) type DatabaseOpener =
    Arc<dyn Fn() -> ProviderResult<Box<dyn BlockNumReader>> + Send + Sync>;

/// Represents complete block information.
#[derive(Debug, Clone, Copy)]
pub struct BlockInfo {
    /// Hash of the block
    pub hash: B256,
    /// Number of the block
    pub number: u64,
    /// Timestamp of the block
    pub timestamp: u64,
}

/// Per-node state tracking for multi-node environments
#[derive(Clone)]
pub struct NodeState<I>
where
    I: EngineTypes,
{
    /// Current block information for this node
    pub current_block_info: Option<BlockInfo>,
    /// Stores payload attributes indexed by block number for this node
    pub payload_attributes: HashMap<u64, PayloadAttributes>,
    /// Tracks the latest block header timestamp for this node
    pub latest_header_time: u64,
    /// Stores payload IDs returned by this node, indexed by block number
    pub payload_id_history: HashMap<u64, PayloadId>,
    /// Stores the next expected payload ID for this node
    pub next_payload_id: Option<PayloadId>,
    /// Stores the latest fork choice state for this node
    pub latest_fork_choice_state: ForkchoiceState,
    /// Stores the most recent built execution payload for this node
    pub latest_payload_built: Option<PayloadAttributes>,
    /// Stores the most recent executed payload for this node
    pub latest_payload_executed: Option<PayloadAttributes>,
    /// Stores the most recent built execution payload envelope for this node
    pub latest_payload_envelope: Option<I::ExecutionPayloadEnvelopeV3>,
    /// Fork base block number for validation (if this node is currently on a fork)
    pub current_fork_base: Option<u64>,
}

impl<I> Default for NodeState<I>
where
    I: EngineTypes,
{
    fn default() -> Self {
        Self {
            current_block_info: None,
            payload_attributes: HashMap::new(),
            latest_header_time: 0,
            payload_id_history: HashMap::new(),
            next_payload_id: None,
            latest_fork_choice_state: ForkchoiceState::default(),
            latest_payload_built: None,
            latest_payload_executed: None,
            latest_payload_envelope: None,
            current_fork_base: None,
        }
    }
}

impl<I> std::fmt::Debug for NodeState<I>
where
    I: EngineTypes,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeState")
            .field("current_block_info", &self.current_block_info)
            .field("payload_attributes", &self.payload_attributes)
            .field("latest_header_time", &self.latest_header_time)
            .field("payload_id_history", &self.payload_id_history)
            .field("next_payload_id", &self.next_payload_id)
            .field("latest_fork_choice_state", &self.latest_fork_choice_state)
            .field("latest_payload_built", &self.latest_payload_built)
            .field("latest_payload_executed", &self.latest_payload_executed)
            .field("latest_payload_envelope", &"<ExecutionPayloadEnvelopeV3>")
            .field("current_fork_base", &self.current_fork_base)
            .finish()
    }
}

/// Represents a test environment.
#[derive(Debug)]
pub struct Environment<I>
where
    I: EngineTypes,
{
    /// Combined clients with both RPC and Engine API endpoints
    pub node_clients: Vec<NodeClient<I>>,
    /// Per-node state tracking
    pub node_states: Vec<NodeState<I>>,
    /// Tracks instance generic.
    _phantom: PhantomData<I>,
    /// Last producer index
    pub last_producer_idx: Option<usize>,
    /// Defines the increment for block timestamps (default: 2 seconds)
    pub block_timestamp_increment: u64,
    /// Number of slots until a block is considered safe
    pub slots_to_safe: u64,
    /// Number of slots until a block is considered finalized
    pub slots_to_finalized: u64,
    /// Registry for tagged blocks, mapping tag names to block info and node index
    pub block_registry: HashMap<String, (BlockInfo, usize)>,
    /// Currently active node index for backward compatibility with single-node actions
    pub active_node_idx: usize,
}

impl<I> Default for Environment<I>
where
    I: EngineTypes,
{
    fn default() -> Self {
        Self {
            node_clients: vec![],
            node_states: vec![],
            _phantom: Default::default(),
            last_producer_idx: None,
            block_timestamp_increment: 2,
            slots_to_safe: 0,
            slots_to_finalized: 0,
            block_registry: HashMap::new(),
            active_node_idx: 0,
        }
    }
}

impl<I> Environment<I>
where
    I: EngineTypes,
{
    /// Get the number of nodes in the environment
    pub const fn node_count(&self) -> usize {
        self.node_clients.len()
    }

    /// Get mutable reference to a specific node's state
    pub fn node_state_mut(&mut self, node_idx: usize) -> Result<&mut NodeState<I>, eyre::Error> {
        let node_count = self.node_count();
        self.node_states.get_mut(node_idx).ok_or_else(|| {
            eyre::eyre!("Node index {} out of bounds (have {} nodes)", node_idx, node_count)
        })
    }

    /// Get immutable reference to a specific node's state
    pub fn node_state(&self, node_idx: usize) -> Result<&NodeState<I>, eyre::Error> {
        self.node_states.get(node_idx).ok_or_else(|| {
            eyre::eyre!("Node index {} out of bounds (have {} nodes)", node_idx, self.node_count())
        })
    }

    /// Get the currently active node's state
    pub fn active_node_state(&self) -> Result<&NodeState<I>, eyre::Error> {
        self.node_state(self.active_node_idx)
    }

    /// Get mutable reference to the currently active node's state
    pub fn active_node_state_mut(&mut self) -> Result<&mut NodeState<I>, eyre::Error> {
        let idx = self.active_node_idx;
        self.node_state_mut(idx)
    }

    /// Set the active node index
    pub fn set_active_node(&mut self, node_idx: usize) -> Result<(), eyre::Error> {
        if node_idx >= self.node_count() {
            return Err(eyre::eyre!(
                "Node index {} out of bounds (have {} nodes)",
                node_idx,
                self.node_count()
            ));
        }
        self.active_node_idx = node_idx;
        Ok(())
    }

    /// Initialize node states when nodes are created
    pub fn initialize_node_states(&mut self, node_count: usize) {
        self.node_states = (0..node_count).map(|_| NodeState::default()).collect();
    }

    /// Get current block info from active node
    pub fn current_block_info(&self) -> Option<BlockInfo> {
        self.active_node_state().ok()?.current_block_info
    }

    /// Set current block info on active node
    pub fn set_current_block_info(&mut self, block_info: BlockInfo) -> Result<(), eyre::Error> {
        self.active_node_state_mut()?.current_block_info = Some(block_info);
        Ok(())
    }
}

/// Builder for creating test scenarios
#[expect(missing_debug_implementations)]
pub struct TestBuilder<I>
where
    I: EngineTypes,
{
    setup: Option<Setup<I>>,
    actions: Vec<ActionBox<I>>,
    env: Environment<I>,
}

impl<I> Default for TestBuilder<I>
where
    I: EngineTypes,
{
    fn default() -> Self {
        Self { setup: None, actions: Vec::new(), env: Default::default() }
    }
}

impl<I> TestBuilder<I>
where
    I: EngineTypes,
{
    /// Create a new test builder
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the test setup
    pub fn with_setup(mut self, setup: Setup<I>) -> Self {
        self.setup = Some(setup);
        self
    }

    /// Set the test setup with chain import from RLP file, see [`Setup::apply_with_import`].
    pub fn with_setup_and_import(
        mut self,
        mut setup: Setup<I>,
        rlp_path: impl Into<std::path::PathBuf>,
    ) -> Self {
        setup.import_rlp_path = Some(rlp_path.into());
        self.setup = Some(setup);
        self
    }

    /// Add an action to the test
    pub fn with_action<A>(mut self, action: A) -> Self
    where
        A: Action<I>,
    {
        self.actions.push(ActionBox::<I>::new(action));
        self
    }

    /// Add multiple actions to the test
    pub fn with_actions<II, A>(mut self, actions: II) -> Self
    where
        II: IntoIterator<Item = A>,
        A: Action<I>,
    {
        self.actions.extend(actions.into_iter().map(ActionBox::new));
        self
    }

    /// Run the test scenario
    pub async fn run<N>(mut self) -> Result<()>
    where
        N: NodeBuilderHelper<Payload = I, ChainSpec: From<ChainSpec>>,
        PayloadAttrTy<N>: From<PayloadAttributes>,
    {
        let mut setup = self.setup.take();

        if let Some(ref mut s) = setup {
            s.apply::<N>(&mut self.env).await?;
        }

        let actions = std::mem::take(&mut self.actions);

        for action in actions {
            action.execute(&mut self.env).await?;
        }

        // explicitly drop the setup to shutdown the nodes
        // after all actions have completed
        drop(setup);

        Ok(())
    }
}
