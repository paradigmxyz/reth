//! Contains RPC handler implementations specific to tracing.

use alloy_eip7928::bal::DecodedBal;
use evm2::evm;
use reth_evm::{EvmEnvFor, EvmTypesFor, TxResultWithStateFor};
use reth_primitives_traits::{BlockTy, RecoveredBlock};
use reth_rpc_convert::RpcConvert;
use reth_rpc_eth_api::{
    helpers::{trace, Call, Trace},
    EthApiTypes, FromEvmError, RpcNodeCore,
};
use reth_rpc_eth_types::{EthApiError, StateCacheDb};
use std::sync::Arc;

use crate::EthApi;

impl<N, Rpc> Trace for EthApi<N, Rpc>
where
    N: RpcNodeCore,
    EthApiError: FromEvmError<N::Evm>,
    Rpc: RpcConvert<Primitives = N::Primitives, Error = EthApiError, Evm = N::Evm>,
    Self: Call,
{
    fn inspect_transaction_in_block_with_hook<I>(
        &self,
        block: &RecoveredBlock<BlockTy<Self::Primitives>>,
        db: &mut StateCacheDb,
        inspector: I,
        target_tx_index: usize,
        bal: Option<&DecodedBal<Arc<evm::Bal>>>,
        before_inspect: impl FnOnce(&mut I, usize),
    ) -> Result<
        (I, TxResultWithStateFor<Self::Evm>, EvmEnvFor<Self::Evm>),
        <Self as EthApiTypes>::Error,
    >
    where
        I: evm2::Inspector<EvmTypesFor<Self::Evm>> + 'static,
    {
        trace::inspect_transaction_in_block_with_hook(
            self,
            block,
            db,
            inspector,
            target_tx_index,
            bal,
            before_inspect,
        )
    }
}
