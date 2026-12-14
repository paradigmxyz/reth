//! Reth compatibility and utils for RPC types
//!
//! This crate various helper functions to convert between reth primitive types and rpc types.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/paradigmxyz/reth/main/assets/reth-docs.png",
    html_favicon_url = "https://avatars0.githubusercontent.com/u/97369466?s=256",
    issue_tracker_base_url = "https://github.com/paradigmxyz/reth/issues/"
)]
#![cfg_attr(not(test), warn(unused_crate_dependencies))]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod fees;
mod rpc;
pub mod transaction;

pub use fees::{CallFees, CallFeesError};
pub use rpc::*;
pub use transaction::{
    ensure_frame_request_fields, normalize_frame_request, normalize_transaction_request,
    EthTxEnvError, RpcConvert, RpcConverter, TransactionConversionError, TryIntoTxEnv,
};

// Re-export traits from reth-rpc-traits
pub use reth_rpc_traits::{
    FromConsensusHeader, FromConsensusTx, SignTxRequestError, SignableTxRequest, TryIntoSimTx,
    TxInfoMapper,
};
