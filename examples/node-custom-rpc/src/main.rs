//! Example of how to use additional rpc namespaces in the reth CLI
//!
//! Run with
//!
//! ```sh
//! cargo run -p node-custom-rpc -- node --http --ws --enable-ext
//! ```
//!
//! This installs an additional RPC method `txpoolExt_transactionCount` that can be queried via [cast](https://github.com/foundry-rs/foundry)
//!
//! ```sh
//! cast rpc txpoolExt_transactionCount
//! ```

#![warn(unused_crate_dependencies)]

use clap::Parser;
use jsonrpsee::{
    core::{RpcResult, SubscriptionResult},
    proc_macros::rpc,
    PendingSubscriptionSink, SubscriptionMessage,
};
use reth_concurrency::_async::time::sleep;
use reth_ethereum::{
    cli::{chainspec::EthereumChainSpecParser, interface::Cli},
    node::EthereumNode,
    pool::TransactionPool,
};
use std::time::Duration;

fn main() {
    Cli::<EthereumChainSpecParser, RethCliTxpoolExt>::parse()
        .run(async move |builder, args| {
            let handle = builder
                // configure default ethereum node
                .node(EthereumNode::default())
                // extend the rpc modules with our custom `TxpoolExt` endpoints
                .extend_rpc_modules(move |ctx| {
                    if !args.enable_ext {
                        return Ok(())
                    }

                    // here we get the configured pool.
                    let pool = ctx.pool().clone();

                    let ext = TxpoolExt { pool };

                    // now we merge our extension namespace into all configured transports
                    ctx.modules.merge_configured(ext.into_rpc())?;

                    println!("txpool extension enabled");

                    Ok(())
                })
                // launch the node with custom rpc
                .launch_with_debug_capabilities()
                .await?;

            handle.wait_for_node_exit().await
        })
        .unwrap();
}

/// Our custom cli args extension that adds one flag to reth default CLI.
#[derive(Debug, Clone, Copy, Default, clap::Args)]
struct RethCliTxpoolExt {
    /// CLI flag to enable the txpool extension namespace
    #[arg(long)]
    pub enable_ext: bool,
}

/// trait interface for a custom rpc namespace: `txpool`
///
/// This defines an additional namespace where all methods are configured as trait functions.
#[rpc(server, namespace = "txpoolExt")]
pub trait TxpoolExtApi {
    /// Returns the number of transactions in the pool.
    #[method(name = "transactionCount")]
    fn transaction_count(&self) -> RpcResult<usize>;

    /// Clears the transaction pool.
    #[method(name = "clearTxpool")]
    fn clear_txpool(&self) -> RpcResult<()>;

    /// Creates a subscription that returns the number of transactions in the pool every 10s.
    #[subscription(name = "subscribeTransactionCount", item = usize)]
    fn subscribe_transaction_count(&self, delay: Option<u64>) -> SubscriptionResult;
}

/// The type that implements the `txpoolExt` rpc namespace trait
pub struct TxpoolExt<Pool> {
    pool: Pool,
}

#[cfg(not(test))]
impl<Pool> TxpoolExtApiServer for TxpoolExt<Pool>
where
    Pool: TransactionPool + 'static,
{
    fn transaction_count(&self) -> RpcResult<usize> {
        Ok(self.pool.pool_size().total)
    }

    fn clear_txpool(&self) -> RpcResult<()> {
        let all_tx_hashes = self.pool.all_transaction_hashes();
        self.pool.remove_transactions(all_tx_hashes);
        Ok(())
    }

    fn subscribe_transaction_count(
        &self,
        pending_subscription_sink: PendingSubscriptionSink,
        delay: Option<u64>,
    ) -> SubscriptionResult {
        let pool = self.pool.clone();
        let delay = delay.unwrap_or(10);
        reth_concurrency::_async::spawn(async move {
            let sink = match pending_subscription_sink.accept().await {
                Ok(sink) => sink,
                Err(e) => {
                    println!("failed to accept subscription: {e}");
                    return;
                }
            };

            loop {
                // stop once the client unsubscribes or disconnects
                reth_concurrency::_async::select! {
                    _ = sink.closed() => break,
                    _ = sleep(Duration::from_secs(delay)) => {}
                }

                let msg = SubscriptionMessage::from(
                    serde_json::value::to_raw_value(&pool.pool_size().total).expect("serialize"),
                );
                if sink.send(msg).await.is_err() {
                    break;
                }
            }
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;
    use alloy_provider::WsConnect;
    use alloy_rpc_client::ClientBuilder;
    use jsonrpsee::server::ServerBuilder;
    use reth_ethereum::pool::noop::NoopTransactionPool;

    #[cfg(test)]
    impl<Pool> TxpoolExtApiServer for TxpoolExt<Pool>
    where
        Pool: TransactionPool + 'static,
    {
        fn transaction_count(&self) -> RpcResult<usize> {
            Ok(self.pool.pool_size().total)
        }

        fn clear_txpool(&self) -> RpcResult<()> {
            let all_tx_hashes = self.pool.all_transaction_hashes();
            self.pool.remove_transactions(all_tx_hashes);
            Ok(())
        }

        fn subscribe_transaction_count(
            &self,
            pending: PendingSubscriptionSink,
            delay: Option<u64>,
        ) -> SubscriptionResult {
            let delay = delay.unwrap_or(10);
            let pool = self.pool.clone();
            reth_concurrency::_async::spawn(async move {
                // Accept the subscription
                let sink = match pending.accept().await {
                    Ok(sink) => sink,
                    Err(err) => {
                        eprintln!("failed to accept subscription: {err}");
                        return;
                    }
                };

                // Send pool size repeatedly, with a 10-second delay
                loop {
                    reth_concurrency::_async::select! {
                        _ = sink.closed() => break,
                        _ = sleep(Duration::from_millis(delay)) => {}
                    }
                    let message = SubscriptionMessage::from(
                        serde_json::value::to_raw_value(&pool.pool_size().total)
                            .expect("serialize usize"),
                    );

                    if sink.send(message).await.is_err() {
                        break;
                    }
                }
            });
            Ok(())
        }
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_call_transaction_count_http() {
        let server_addr = start_server().await;
        let uri = format!("http://{server_addr}");
        let client = ClientBuilder::default().http(uri.parse().unwrap());
        let count: usize = client.request_noparams("txpoolExt_transactionCount").await.unwrap();
        assert_eq!(count, 0);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_call_clear_txpool_http() {
        let server_addr = start_server().await;
        let uri = format!("http://{server_addr}");
        let client = ClientBuilder::default().http(uri.parse().unwrap());
        let () = client.request_noparams("txpoolExt_clearTxpool").await.unwrap();
        let count: usize = client.request_noparams("txpoolExt_transactionCount").await.unwrap();
        assert_eq!(count, 0);
    }

    #[reth_concurrency::test(flavor = "multi_thread")]
    async fn test_subscribe_transaction_count_ws() {
        let server_addr = start_server().await;
        let ws_url = format!("ws://{server_addr}");
        let client = ClientBuilder::default().ws(WsConnect::new(ws_url)).await.unwrap();

        // Marking the call as a subscription makes the client track its notifications.
        let mut call = client.request("txpoolExt_subscribeTransactionCount", (None::<u64>,));
        call.set_is_subscription();
        let sub_id: B256 = call.await.expect("failed to subscribe");
        let mut sub =
            client.get_subscription::<usize>(sub_id).await.expect("failed to get subscription");

        let first = sub.recv().await.unwrap();
        assert_eq!(first, 0, "expected initial count to be 0");

        let second = sub.recv().await.unwrap();
        assert_eq!(second, 0, "still expected 0 from our NoopTransactionPool");
    }

    async fn start_server() -> std::net::SocketAddr {
        let server = ServerBuilder::default().build("127.0.0.1:0").await.unwrap();
        let addr = server.local_addr().unwrap();
        let pool = NoopTransactionPool::default();
        let api = TxpoolExt { pool };
        let server_handle = server.start(api.into_rpc());

        reth_concurrency::_async::spawn(server_handle.stopped());

        addr
    }
}
