use std::collections::{HashMap, HashSet};

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
use std::sync::Arc;

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
use ckb_sdk::traits::{
    CellCollector, CellDepResolver, HeaderDepResolver, TransactionDependencyProvider,
};
use ckb_sdk::RpcError;
use ckb_types::{core::TransactionView, packed, prelude::IntoTransactionView as _};
use ractor::{concurrency::Duration, Actor, ActorProcessingErr, ActorRef, RpcReplyPort};
use strum::AsRefStr;
use tracing::{debug, trace};

use crate::{
    ckb::contracts::{get_script_by_contract, Contract},
    utils::actor::ActorHandleLogGuard,
};
use fiber_types::Hash256;

#[cfg(not(target_arch = "wasm32"))]
use fiber_types::serde_utils::EntityHex;
#[cfg(not(target_arch = "wasm32"))]
use serde::{Deserialize, Serialize};
#[cfg(not(target_arch = "wasm32"))]
use serde_with::serde_as;

use super::{
    funding::{FundingContext, LiveCellsExclusionMap},
    signer::LocalSigner,
    tx_tracing_actor::{
        CkbTxTracer, CkbTxTracingActor, CkbTxTracingArguments, CkbTxTracingMessage,
    },
    CkbConfig, FundingError, FundingRequest, FundingTx,
};

pub struct CkbChainActor {}

/// Minimal in-memory CKB RPC/indexer backend seam for running the real
/// production [`CkbChainActor`] inside deterministic simulations.
#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
#[async_trait::async_trait]
pub trait SimulatedCkbActorBackend: Send + Sync + std::fmt::Debug {
    /// Optional per-node actor fault injection hook (`Slow` / `Timeout` / `Offline`).
    async fn before_actor_request(&self, request: &'static str) -> anyhow::Result<()> {
        let _ = request;
        Ok(())
    }
    /// CKB RPC client shared with [`CkbTxTracingActor`] and [`FundingTx::update_for_peer`].
    fn chain_client(&self) -> Arc<dyn super::client::CkbChainClient>;
    /// Cell dep resolver for funding transaction balancing.
    fn cell_dep_resolver(&self) -> Box<dyn CellDepResolver + Send + Sync>;
    /// Header dep resolver for funding transaction balancing.
    fn header_dep_resolver(&self) -> Box<dyn HeaderDepResolver + Send + Sync>;
    /// Cell collector for funding transaction balancing (wrapped by production `TakingCollector`).
    fn cell_collector(&self) -> Box<dyn CellCollector + Send + Sync>;
    /// Transaction dependency provider for funding balancing and `LocalSigner`.
    fn tx_dep_provider(&self) -> Box<dyn TransactionDependencyProvider + Send + Sync>;
    /// Synchronous pool/chain spent check for `TakingCollector::collect_live_cells`
    /// without invoking `tokio::task::block_in_place` on single-threaded Turmoil runtimes.
    fn is_cell_spent_sync(&self, out_point: &packed::OutPoint) -> bool;
    /// Submit a signed transaction to the simulated CKB chain.
    async fn send_transaction(&self, tx: TransactionView) -> Result<(), RpcError>;
}

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
struct BoxedTxDepProvider(Box<dyn TransactionDependencyProvider + Send + Sync>);

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
#[async_trait::async_trait]
impl TransactionDependencyProvider for BoxedTxDepProvider {
    async fn get_transaction_async(
        &self,
        tx_hash: &packed::Byte32,
    ) -> Result<TransactionView, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_transaction_async(tx_hash).await
    }

    async fn get_cell_async(
        &self,
        out_point: &packed::OutPoint,
    ) -> Result<packed::CellOutput, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_cell_async(out_point).await
    }

    async fn get_cell_data_async(
        &self,
        out_point: &packed::OutPoint,
    ) -> Result<ckb_types::bytes::Bytes, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_cell_data_async(out_point).await
    }

    async fn get_header_async(
        &self,
        block_hash: &packed::Byte32,
    ) -> Result<ckb_types::core::HeaderView, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_header_async(block_hash).await
    }

    async fn get_block_extension_async(
        &self,
        block_hash: &packed::Byte32,
    ) -> Result<Option<packed::Bytes>, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_block_extension_async(block_hash).await
    }

    fn get_transaction(
        &self,
        tx_hash: &packed::Byte32,
    ) -> Result<TransactionView, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_transaction(tx_hash)
    }

    fn get_cell(
        &self,
        out_point: &packed::OutPoint,
    ) -> Result<packed::CellOutput, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_cell(out_point)
    }

    fn get_cell_data(
        &self,
        out_point: &packed::OutPoint,
    ) -> Result<ckb_types::bytes::Bytes, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_cell_data(out_point)
    }

    fn get_header(
        &self,
        block_hash: &packed::Byte32,
    ) -> Result<ckb_types::core::HeaderView, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_header(block_hash)
    }

    fn get_block_extension(
        &self,
        block_hash: &packed::Byte32,
    ) -> Result<Option<packed::Bytes>, ckb_sdk::traits::TransactionDependencyError> {
        self.0.get_block_extension(block_hash)
    }
}

/// Simulation wrapper that boots the real production [`CkbChainActor`] logic
/// against an in-memory [`SimulatedCkbActorBackend`] and in-memory `SecretKey`.
#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
pub struct SimulatedCkbChainActor {
    secret_key: secp256k1::SecretKey,
    backend: Arc<dyn SimulatedCkbActorBackend>,
}

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
impl SimulatedCkbChainActor {
    pub fn new(
        secret_key: secp256k1::SecretKey,
        backend: Arc<dyn SimulatedCkbActorBackend>,
    ) -> Self {
        Self {
            secret_key,
            backend,
        }
    }
}

#[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
#[async_trait::async_trait]
impl Actor for SimulatedCkbChainActor {
    type Msg = CkbChainMessage;
    type State = CkbChainState;
    type Arguments = CkbConfig;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        config: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let signer = LocalSigner::new(self.secret_key);
        let funding_source_lock_script =
            get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
        let ckb_tx_tracing_actor = Actor::spawn_linked(
            None,
            CkbTxTracingActor::with_client(self.backend.chain_client()),
            CkbTxTracingArguments {
                rpc_url: config.rpc_url.clone(),
                polling_interval: Duration::from_millis(config.tx_tracing_polling_interval_ms),
            },
            myself.into(),
        )
        .await?
        .0;
        Ok(CkbChainState {
            config,
            signer,
            funding_source_lock_script,
            ckb_tx_tracing_actor,
            live_cells_exclusion_map: Default::default(),
            local_funded_inputs_by_tx: Default::default(),
            simulated_backend: Some(self.backend.clone()),
        })
    }

    async fn post_stop(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        CkbChainActor {}.post_stop(myself, state).await
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        crate::simulation::before_actor_message(myself.get_id()).await;
        // Only inject CKB RPC faults on actual RPC-backed operations; `CreateTxTracer`
        // is an in-process registration whose polling loop already goes through CKB RPC.
        let request = match &message {
            CkbChainMessage::Fund(..) => Some("Fund"),
            CkbChainMessage::BuildUnsignedFundingTx { .. } => Some("BuildUnsignedFundingTx"),
            CkbChainMessage::VerifyFundingTx { .. } => Some("VerifyFundingTx"),
            CkbChainMessage::Sign(..) => Some("Sign"),
            CkbChainMessage::SendTx(..) => Some("SendTx"),
            _ => None,
        };
        if let Some(request) = request {
            if self.backend.before_actor_request(request).await.is_err() {
                return Ok(());
            }
        }
        CkbChainActor {}.handle(myself, message, state).await
    }
}

const ACTOR_HANDLE_WARN_THRESHOLD_MS: u64 = 15_000;

#[derive(Clone, Debug)]
pub struct CkbChainState {
    config: CkbConfig,
    ckb_tx_tracing_actor: ActorRef<CkbTxTracingMessage>,
    signer: LocalSigner,
    funding_source_lock_script: packed::Script,
    live_cells_exclusion_map: LiveCellsExclusionMap,
    local_funded_inputs_by_tx: HashMap<packed::Byte32, HashSet<packed::OutPoint>>,
    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
    simulated_backend: Option<Arc<dyn SimulatedCkbActorBackend>>,
}

impl CkbChainState {
    /// Lets the watchtower see this actor's funding inputs (`held_cells`).
    fn publish_held(&self) {
        super::held_cells::hold_funding(
            self.live_cells_exclusion_map.holder(),
            self.live_cells_exclusion_map.input_out_points(),
        );
    }
}

#[derive(Debug, AsRefStr)]
pub enum CkbChainMessage {
    Fund(
        FundingTx,
        FundingRequest,
        RpcReplyPort<Result<FundingTx, FundingError>>,
    ),
    /// Build an unsigned funding transaction for external signing.
    /// The user will sign this transaction with their own wallet.
    BuildUnsignedFundingTx {
        funding_tx: FundingTx,
        request: FundingRequest,
        funding_source_lock_script: packed::Script,
        funding_source_lock_script_cell_deps: Vec<packed::CellDep>,
        funding_cell_lock_script: packed::Script,
        reply: RpcReplyPort<Result<FundingTx, FundingError>>,
    },
    VerifyFundingTx {
        local_tx: packed::Transaction,
        remote_tx: packed::Transaction,
        funding_cell_lock_script: packed::Script,
        funding_udt_type_script: Option<packed::Script>,
        funding_source_lock_script: Option<packed::Script>,
        funding_fee_rate: u64,
        reply: RpcReplyPort<Result<(), FundingError>>,
    },
    /// Query the node's own local funding source lock script, if configured.
    GetFundingSourceLockScript(RpcReplyPort<Option<packed::Script>>),
    /// Add funding tx. This is used to reestablish a channel that is not ready yet.
    /// Adding a funding tx will add its used input cells to the exclusion list.
    AddFundingTx(FundingTx),
    /// Remove a funding tx to release the used live cells.
    /// RemoveFundingTx(tx_hash)
    RemoveFundingTx(Hash256),
    /// Notify that the funding tx has been committed and the used live cells will become dead soon.
    /// CommitFundingTx(tx_hash, commit_block_number),
    CommitFundingTx(Hash256, u64),
    Sign(FundingTx, RpcReplyPort<Result<FundingTx, FundingError>>),
    SendTx(TransactionView, RpcReplyPort<Result<(), RpcError>>),
    CreateTxTracer(CkbTxTracer),
    RemoveTxTracers(Hash256),
    ReportSendTxError(Hash256, RpcError),

    Stop,
}

#[async_trait::async_trait]
impl Actor for CkbChainActor {
    type Msg = CkbChainMessage;
    type State = CkbChainState;
    type Arguments = CkbConfig;
    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        config: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let secret_key = config.read_secret_key()?;
        let signer = LocalSigner::new(secret_key);
        let funding_source_lock_script =
            get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
        let ckb_tx_tracing_actor = Actor::spawn_linked(
            Some(format!(
                "{}/ckb-tx-tracing",
                myself.get_name().as_deref().unwrap_or_default()
            )),
            CkbTxTracingActor::new(),
            CkbTxTracingArguments {
                rpc_url: config.rpc_url.clone(),
                polling_interval: Duration::from_millis(config.tx_tracing_polling_interval_ms),
            },
            myself.into(),
        )
        .await?
        .0;
        Ok(CkbChainState {
            config,
            signer,
            funding_source_lock_script,
            ckb_tx_tracing_actor,
            live_cells_exclusion_map: Default::default(),
            local_funded_inputs_by_tx: Default::default(),
            #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
            simulated_backend: None,
        })
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        super::held_cells::hold_funding(state.live_cells_exclusion_map.holder(), vec![]);
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "CkbChainActor",
            message.as_ref().to_string(),
            "fiber.ckb_chain_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            CkbChainMessage::Fund(tx, request, reply_port) => {
                debug!(
                    "[{}] Funding request received: local_amount={}, remote_amount={}, local_reserved_ckb={}, remote_reserved_ckb={}, fee_rate={}, has_udt={}, has_existing_tx={}",
                    myself.get_name().unwrap_or_default(),
                    request.local_amount,
                    request.remote_amount,
                    request.local_reserved_ckb_amount,
                    request.remote_reserved_ckb_amount,
                    request.funding_fee_rate,
                    request.udt_type_script.is_some(),
                    tx.as_ref().is_some(),
                );
                let prev_tx_hash = tx.as_ref().map(|t| t.hash());
                let prev_inputs: HashSet<packed::OutPoint> = tx
                    .as_ref()
                    .map(|t| t.input_pts_iter().collect())
                    .unwrap_or_default();
                let mut local_inputs = prev_tx_hash
                    .as_ref()
                    .and_then(|hash| state.local_funded_inputs_by_tx.get(hash).cloned())
                    .unwrap_or_default();
                let context = state.build_funding_context(
                    request.script.clone(),
                    request.udt_type_script.clone(),
                    None,
                );
                let result = match state.config.funding_tx_shell_builder_as_deref() {
                    None => {
                        #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
                        if let Some(backend) = state.simulated_backend.clone() {
                            tx.fulfill_with_backend(
                                request,
                                context,
                                &mut state.live_cells_exclusion_map,
                                backend,
                            )
                            .await
                        } else {
                            tx.fulfill(request, context, &mut state.live_cells_exclusion_map)
                                .await
                        }
                        #[cfg(not(all(feature = "simulation", not(target_arch = "wasm32"))))]
                        {
                            tx.fulfill(request, context, &mut state.live_cells_exclusion_map)
                                .await
                        }
                    }
                    Some(shell_script) => fund_via_shell(shell_script, tx, request, context).await,
                };
                state.publish_held();
                match &result {
                    Ok(funding_tx) => {
                        if let Some(inner) = funding_tx.as_ref() {
                            local_inputs.extend(
                                inner
                                    .input_pts_iter()
                                    .filter(|out_point| !prev_inputs.contains(out_point)),
                            );
                            state
                                .local_funded_inputs_by_tx
                                .insert(inner.hash(), local_inputs);
                        }
                        debug!(
                            "[{}] Funding request succeeded: tx_hash={:?}",
                            myself.get_name().unwrap_or_default(),
                            funding_tx.as_ref().map(|t| t.hash()),
                        );
                    }
                    Err(err) => debug!(
                        "[{}] Funding request failed: {}",
                        myself.get_name().unwrap_or_default(),
                        err,
                    ),
                }
                let _ = reply_port.send(result);
            }
            CkbChainMessage::BuildUnsignedFundingTx {
                funding_tx,
                request,
                funding_source_lock_script,
                funding_source_lock_script_cell_deps,
                funding_cell_lock_script,
                reply,
            } => {
                debug!(
                    "[{}] BuildUnsignedFundingTx: local_amount={}, remote_amount={}, fee_rate={}, has_udt={}, funding_source_lock_hash={}",
                    myself.get_name().unwrap_or_default(),
                    request.local_amount,
                    request.remote_amount,
                    request.funding_fee_rate,
                    request.udt_type_script.is_some(),
                    funding_source_lock_script.calc_script_hash(),
                );
                if funding_source_lock_script == state.funding_source_lock_script {
                    let _ = reply.send(Err(FundingError::ExternalFundingUsesLocalLock));
                    return Ok(());
                }
                let context = FundingContext {
                    rpc_url: state.config.rpc_url.clone(),
                    funding_source_lock_script,
                    funding_source_lock_script_cell_deps,
                    funding_cell_lock_script,
                    funding_udt_type_script: request.udt_type_script.clone(),
                };
                #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
                let result = if let Some(backend) = state.simulated_backend.clone() {
                    funding_tx
                        .fulfill_with_backend(
                            request,
                            context,
                            &mut state.live_cells_exclusion_map,
                            backend,
                        )
                        .await
                } else {
                    funding_tx
                        .build_unsigned_for_external_funding(
                            request,
                            context,
                            &mut state.live_cells_exclusion_map,
                        )
                        .await
                };
                #[cfg(not(all(feature = "simulation", not(target_arch = "wasm32"))))]
                let result = funding_tx
                    .build_unsigned_for_external_funding(
                        request,
                        context,
                        &mut state.live_cells_exclusion_map,
                    )
                    .await;
                state.publish_held();
                if let Err(ref err) = result {
                    debug!(
                        "[{}] BuildUnsignedFundingTx failed: {}",
                        myself.get_name().unwrap_or_default(),
                        err,
                    );
                }
                let _ = reply.send(result);
            }
            CkbChainMessage::VerifyFundingTx {
                local_tx,
                remote_tx,
                funding_cell_lock_script,
                funding_udt_type_script,
                funding_source_lock_script,
                funding_fee_rate,
                reply,
            } => {
                let local_tx_hash = local_tx.calc_tx_hash();
                let remote_tx_hash = remote_tx.calc_tx_hash();
                debug!(
                    "[{}] VerifyFundingTx: local_tx_hash={}, remote_tx_hash={}",
                    myself.get_name().unwrap_or_default(),
                    local_tx_hash,
                    remote_tx_hash,
                );
                let mut funding_tx: FundingTx = local_tx.into();
                let context = state.build_funding_context(
                    funding_cell_lock_script,
                    funding_udt_type_script,
                    funding_source_lock_script,
                );
                #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
                let result = if let Some(backend) = state.simulated_backend.clone() {
                    funding_tx
                        .update_for_peer_with_backend(
                            remote_tx.into_view(),
                            context,
                            funding_fee_rate,
                            backend,
                        )
                        .await
                } else {
                    funding_tx
                        .update_for_peer(remote_tx.into_view(), context, funding_fee_rate)
                        .await
                };
                #[cfg(not(all(feature = "simulation", not(target_arch = "wasm32"))))]
                let result = funding_tx
                    .update_for_peer(remote_tx.into_view(), context, funding_fee_rate)
                    .await;
                match &result {
                    Ok(()) => {
                        // The channel will replace its funding tx with the verified peer tx, so the
                        // reserved inputs must follow the new hash. Otherwise the old local hash
                        // leaks in the exclusion map and keeps wallet cells locked forever.
                        state
                            .live_cells_exclusion_map
                            .migrate_funding_tx(&local_tx_hash, &funding_tx);
                        if let Some(new_tx) = funding_tx.as_ref() {
                            if let Some(local_inputs) =
                                state.local_funded_inputs_by_tx.remove(&local_tx_hash)
                            {
                                state
                                    .local_funded_inputs_by_tx
                                    .insert(new_tx.hash(), local_inputs);
                            } else {
                                state
                                    .local_funded_inputs_by_tx
                                    .entry(new_tx.hash())
                                    .or_default();
                            }
                        }
                        state.publish_held();
                    }
                    Err(err) => {
                        debug!(
                            "[{}] VerifyFundingTx failed for remote_tx_hash={}: {}",
                            myself.get_name().unwrap_or_default(),
                            remote_tx_hash,
                            err,
                        );
                    }
                }
                let _ = reply.send(result);
            }
            CkbChainMessage::GetFundingSourceLockScript(reply) => {
                let _ = reply.send(Some(state.funding_source_lock_script.clone()));
            }
            CkbChainMessage::AddFundingTx(tx) => {
                state.live_cells_exclusion_map.add_funding_tx(&tx);
                state.publish_held();
            }
            CkbChainMessage::RemoveFundingTx(tx_hash) => {
                let tx_hash: packed::Byte32 = tx_hash.into();
                state.live_cells_exclusion_map.remove(&tx_hash);
                state.local_funded_inputs_by_tx.remove(&tx_hash);
                state.publish_held();
            }
            CkbChainMessage::CommitFundingTx(tx_hash, commit_block_number) => {
                let tx_hash: packed::Byte32 = tx_hash.into();
                state
                    .live_cells_exclusion_map
                    .commit(&tx_hash, commit_block_number);
                state.local_funded_inputs_by_tx.remove(&tx_hash);
            }
            CkbChainMessage::Sign(tx, reply_port) => {
                if !reply_port.is_closed() {
                    let tx_hash = tx.as_ref().map(|t| t.hash());
                    let allowed_local_inputs = tx_hash
                        .as_ref()
                        .and_then(|hash| state.local_funded_inputs_by_tx.get(hash).cloned());
                    debug!(
                        "[{}] Signing funding tx: tx_hash={:?}",
                        myself.get_name().unwrap_or_default(),
                        tx_hash,
                    );
                    let rpc_url = state.config.rpc_url.clone();
                    #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
                    let result = if let Some(backend) = state.simulated_backend.as_ref() {
                        let tx_dep_provider = BoxedTxDepProvider(backend.tx_dep_provider());
                        state
                            .signer
                            .sign_funding_tx_with_provider(
                                tx,
                                &tx_dep_provider,
                                &state.funding_source_lock_script,
                                allowed_local_inputs.as_ref(),
                            )
                            .await
                    } else {
                        state
                            .signer
                            .sign_funding_tx(
                                tx,
                                rpc_url,
                                &state.funding_source_lock_script,
                                allowed_local_inputs.as_ref(),
                            )
                            .await
                    };
                    #[cfg(not(all(feature = "simulation", not(target_arch = "wasm32"))))]
                    let result = state
                        .signer
                        .sign_funding_tx(
                            tx,
                            rpc_url,
                            &state.funding_source_lock_script,
                            allowed_local_inputs.as_ref(),
                        )
                        .await;
                    match &result {
                        Ok(signed) => debug!(
                            "[{}] Funding tx signed: tx_hash={:?}",
                            myself.get_name().unwrap_or_default(),
                            signed.as_ref().map(|t| t.hash()),
                        ),
                        Err(err) => debug!(
                            "[{}] Funding tx signing failed for {:?}: {}",
                            myself.get_name().unwrap_or_default(),
                            tx_hash,
                            err,
                        ),
                    }
                    if !reply_port.is_closed() {
                        // ignore error
                        let _ = reply_port.send(result);
                    }
                }
            }
            CkbChainMessage::SendTx(tx, reply_port) => {
                trace!(
                    "[{}] Sending tx {} to CKB node",
                    myself.get_name().unwrap_or_default(),
                    tx.hash(),
                );
                #[cfg(all(feature = "simulation", not(target_arch = "wasm32")))]
                let send_result = if let Some(backend) = state.simulated_backend.as_ref() {
                    backend.send_transaction(tx.clone()).await
                } else {
                    let ckb_client = state.config.ckb_rpc_client();
                    ckb_client
                        .send_transaction(tx.data().into(), None)
                        .await
                        .map(|_| ())
                };
                #[cfg(not(all(feature = "simulation", not(target_arch = "wasm32"))))]
                let send_result = {
                    let ckb_client = state.config.ckb_rpc_client();
                    ckb_client
                        .send_transaction(tx.data().into(), None)
                        .await
                        .map(|_| ())
                };
                let result = match send_result {
                    Ok(()) => {
                        debug!(
                            "[{}] Tx {} accepted by CKB node",
                            myself.get_name().unwrap_or_default(),
                            tx.hash(),
                        );
                        Ok(())
                    }
                    Err(err) => {
                        //FIXME(yukang): RBF or duplicated transaction handling
                        match err {
                            RpcError::Rpc(e) if e.code.code() == -1107 => {
                                tracing::warn!(
                                    "[{}] transaction { } already in pool",
                                    myself.get_name().unwrap_or_default(),
                                    tx.hash(),
                                );
                                Ok(())
                            }
                            // PoolRejectedRBF: another transaction in the pool spends an input of
                            // this one, and this one cannot replace it. It was taken for "already
                            // in pool", so a funding that lost its input waited for its own
                            // timeout (LSP2, 2026-10-28).
                            RpcError::Rpc(ref e) if super::is_pool_conflict_code(e.code.code()) => {
                                tracing::error!(
                                    "[{}] transaction {} conflicts with one in the pool: {:?}",
                                    myself.get_name().unwrap_or_default(),
                                    tx.hash(),
                                    err
                                );
                                Err(err)
                            }
                            _ => {
                                tracing::error!(
                                    "[{}] send transaction {} failed: {:?}",
                                    myself.get_name().unwrap_or_default(),
                                    tx.hash(),
                                    err
                                );
                                Err(err)
                            }
                        }
                    }
                };
                if !reply_port.is_closed() {
                    // ignore error
                    let _ = reply_port.send(result);
                }
            }

            CkbChainMessage::CreateTxTracer(tracer) => {
                debug!(
                    "[{}] trace transaction {} with {} confs",
                    myself.get_name().unwrap_or_default(),
                    tracer.tx_hash,
                    tracer.confirmations
                );
                state
                    .ckb_tx_tracing_actor
                    .send_message(CkbTxTracingMessage::CreateTracer(tracer))?;
            }
            CkbChainMessage::RemoveTxTracers(tx_hash) => {
                state
                    .ckb_tx_tracing_actor
                    .send_message(CkbTxTracingMessage::RemoveTracers(tx_hash))?;
            }
            CkbChainMessage::ReportSendTxError(tx_hash, err) => {
                state
                    .ckb_tx_tracing_actor
                    .send_message(CkbTxTracingMessage::ReportSendTxError(tx_hash, err))?;
            }

            CkbChainMessage::Stop => {
                myself.stop(Some("stop received".to_string()));
            }
        }

        Ok(())
    }
}

impl CkbChainState {
    fn build_funding_context(
        &self,
        funding_cell_lock_script: packed::Script,
        funding_udt_type_script: Option<packed::Script>,
        funding_source_lock_script: Option<packed::Script>,
    ) -> FundingContext {
        FundingContext {
            rpc_url: self.config.rpc_url.clone(),
            funding_source_lock_script: funding_source_lock_script
                .unwrap_or_else(|| self.funding_source_lock_script.clone()),
            funding_source_lock_script_cell_deps: Vec::new(),
            funding_cell_lock_script,
            funding_udt_type_script,
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[serde_as]
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct FundingTxShellBuilderInput {
    tx: ckb_jsonrpc_types::Transaction,
    request: FundingRequest,
    rpc_url: String,
    #[serde_as(as = "EntityHex")]
    funding_source_lock_script: packed::Script,
}

#[cfg(not(target_arch = "wasm32"))]
async fn fund_via_shell(
    shell_script: &str,
    mut tx: FundingTx,
    request: FundingRequest,
    context: FundingContext,
) -> Result<FundingTx, FundingError> {
    #[cfg(feature = "simulation")]
    if crate::simulation::is_running() {
        return Err(FundingError::CkbTxBuilderError(
            ckb_sdk::tx_builder::TxBuilderError::Other(anyhow::anyhow!(
                "fund_via_shell is disabled during deterministic simulation"
            )),
        ));
    }
    use std::process::Stdio;
    use tokio::{io::AsyncWriteExt, process::Command};
    let (executable, arg) = if cfg!(target_os = "windows") {
        ("cmd", "/C")
    } else {
        ("sh", "-c")
    };
    let mut child = Command::new(executable)
        .arg(arg)
        .arg(shell_script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let input = FundingTxShellBuilderInput {
        tx: tx.take().map(|tx| tx.data().into()).unwrap_or_default(),
        request,
        rpc_url: context.rpc_url,
        funding_source_lock_script: context.funding_source_lock_script,
    };
    let mut stdin = child.stdin.take().expect("failed to get stdin");
    let input_json = serde_json::to_string(&input)?;
    stdin.write_all(input_json.as_bytes()).await?;

    let output = child.wait_with_output().await?;
    if output.status.success() {
        let out_tx_json = String::from_utf8(output.stdout)?;
        let tx: ckb_jsonrpc_types::Transaction = serde_json::from_str(&out_tx_json)?;
        let tx: packed::Transaction = tx.into();
        let tx: FundingTx = tx.into_view().into();
        Ok(tx)
    } else {
        let err = String::from_utf8(output.stderr)?;
        Err(FundingError::CkbTxBuilderError(
            ckb_sdk::tx_builder::TxBuilderError::Other(anyhow::anyhow!(err)),
        ))
    }
}

#[cfg(target_arch = "wasm32")]
async fn fund_via_shell(
    _shell_script: &str,
    _tx: FundingTx,
    _request: FundingRequest,
    _context: FundingContext,
) -> Result<FundingTx, FundingError> {
    // Never called in WASM
    unreachable!();
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[cfg(test)]
mod tests;
