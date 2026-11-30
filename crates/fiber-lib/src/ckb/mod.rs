mod actor;
mod error;
mod funding;
pub(crate) mod held_cells;
mod jsonrpc_types_convert;
pub mod signer;
mod tx_tracing_actor;

pub use actor::{CkbChainActor, CkbChainMessage};

pub use client::{GetCellsResponse, GetShutdownTxResponse, GetTxResponse};
pub use config::{CkbConfig, UdtCfgInfosExt, DEFAULT_CKB_BASE_DIR_NAME};
pub use error::{CkbChainError, FundingError};
pub use fiber_types::{UdtArgInfo, UdtCellDep, UdtCfgInfos, UdtDep, UdtScript};
#[cfg(test)]
pub(crate) use funding::FundingContext;
#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
pub use funding::LiveCellsExclusionMap;
#[cfg(all(test, not(all(feature = "simulation", not(target_arch = "wasm32")))))]
pub(crate) use funding::LiveCellsExclusionMap;
pub(crate) use funding::{
    is_secp_sighash_placeholder_witness, validate_peer_funding_tx_complexity,
};
pub use funding::{FundingRequest, FundingTx};
pub use signer::LocalSigner;
pub(crate) use tx_tracing_actor::{
    is_permanent_send_tx_error, is_pool_conflict, is_pool_conflict_code,
};
pub use tx_tracing_actor::{CkbTxTracer, CkbTxTracingMask, CkbTxTracingResult};

#[cfg(all(test, not(all(feature = "simulation", not(target_arch = "wasm32")))))]
pub(crate) use tx_tracing_actor::{CkbTxTracingActor, CkbTxTracingArguments, CkbTxTracingMessage};
#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
pub use tx_tracing_actor::{
    CkbTxTracingActor, CkbTxTracingArguments, CkbTxTracingMessage, SimulatedCkbTracingBackend,
};

pub mod client;
pub mod config;
pub mod contracts;

#[cfg(any(
    test,
    feature = "bench",
    all(feature = "simulation", not(target_arch = "wasm32"))
))]
pub mod tests;
