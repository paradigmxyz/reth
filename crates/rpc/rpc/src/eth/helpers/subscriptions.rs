//! Contains RPC handler implementations specific to streams subscriptions.

use reth_chain_state::{CanonStateNotificationStream, CanonStateSubscriptions};
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_api::{helpers::EthSubscriptions, RpcNodeCore};
use reth_rpc_eth_types::EthApiError;

use crate::EthApi;

impl<N, Rpc> EthSubscriptions for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError>,
{
    fn rpc_canonical_state_stream(&self) -> CanonStateNotificationStream<Self::Primitives> {
        let receiver = self.inner.canonical_state_feed.subscribe(|sender| {
            // Attach before returning to the caller. The RPC runtime wakes the individual
            // subscribers so the canonical state writer only wakes one receiver for this API.
            let notifications = self.provider().canonical_state_stream();
            let this = self.clone();
            self.inner.task_spawner().spawn_task(async move {
                this.inner.canonical_state_feed.produce(sender, notifications, Some).await;
            });
        });
        CanonStateNotificationStream::new(receiver)
    }
}
