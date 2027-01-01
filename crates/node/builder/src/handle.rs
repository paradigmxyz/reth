use std::fmt;

use reth_node_api::FullNodeComponents;
use reth_node_core::exit::NodeExitFuture;

use crate::{node::FullNode, rpc::RethRpcAddOns};

/// A Handle to the launched node.
#[must_use = "Needs to await the node exit future"]
pub struct NodeHandle<Node: FullNodeComponents, AddOns: RethRpcAddOns<Node>> {
    /// All node components.
    pub node: FullNode<Node, AddOns>,
    /// The exit future of the node.
    pub node_exit_future: NodeExitFuture,
}

impl<Node, AddOns> NodeHandle<Node, AddOns>
where
    Node: FullNodeComponents,
    AddOns: RethRpcAddOns<Node>,
{
    /// Waits for the node to exit, if it was configured to exit, or for a shutdown request.
    ///
    /// On a [`shutdown request`](reth_tasks::Runtime::on_shutdown_request) it stops the RPC
    /// servers and waits for their in-flight calls before returning, while the tasks those calls
    /// depend on still run.
    pub async fn wait_for_node_exit(self) -> eyre::Result<()> {
        let Self { node, node_exit_future } = self;
        let shutdown_request = node.task_executor.on_shutdown_request();
        reth_concurrency::_async::select! {
            res = node_exit_future => res,
            () = shutdown_request => {
                let rpc = node.rpc_server_handle().clone();
                if rpc.clone().stop().is_ok() {
                    rpc.stopped().await;
                }
                Ok(())
            }
        }
    }
}

impl<Node, AddOns> fmt::Debug for NodeHandle<Node, AddOns>
where
    Node: FullNodeComponents,
    AddOns: RethRpcAddOns<Node>,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NodeHandle")
            .field("node", &"...")
            .field("node_exit_future", &self.node_exit_future)
            .finish()
    }
}
