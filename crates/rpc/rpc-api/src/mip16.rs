use jsonrpsee::{core::RpcResult, proc_macros::rpc};
use serde_json::Value;

/// MIP-16 block-aligned paginated history query RPC interface (`eth_query*`).
#[rpc(server, namespace = "eth")]
pub trait Mip16Api {
    /// Queries blocks matching optional filters.
    #[method(name = "queryBlocks")]
    async fn query_blocks(&self, req: Value) -> RpcResult<Value>;

    /// Queries merged transaction + receipt records matching optional filters.
    #[method(name = "queryTransactions")]
    async fn query_transactions(&self, req: Value) -> RpcResult<Value>;

    /// Queries event logs matching optional filters.
    #[method(name = "queryLogs")]
    async fn query_logs(&self, req: Value) -> RpcResult<Value>;

    /// Queries flattened call/create/selfdestruct trace frames matching optional filters.
    #[method(name = "queryTraces")]
    async fn query_traces(&self, req: Value) -> RpcResult<Value>;

    /// Queries native ETH value transfer frames matching optional filters.
    #[method(name = "queryTransfers")]
    async fn query_transfers(&self, req: Value) -> RpcResult<Value>;
}
