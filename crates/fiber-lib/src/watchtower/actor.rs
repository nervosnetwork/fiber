use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use anyhow::anyhow;
use ckb_hash::new_blake2b;
use ckb_jsonrpc_types::{Either, Status};
use ckb_sdk::{
    rpc::ckb_indexer::{Cell, Order, ScriptType, SearchKey, SearchKeyFilter, SearchMode},
    traits::{CellCollector, CellQueryOptions, ValueRangeOption},
    transaction::builder::FeeCalculator,
    util::blake160,
    CkbRpcClient, RpcError, Since, SinceType,
};
use ckb_types::{
    self,
    core::{Capacity, EpochNumberWithFraction, HeaderView, TransactionBuilder, TransactionView},
    packed::{Bytes, CellInput, CellOutput, OutPoint, Script, Transaction, WitnessArgs},
    prelude::*,
};
use molecule::prelude::Entity;
use ractor::{Actor, ActorProcessingErr, ActorRef};
use strum::AsRefStr;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::{
    ckb::{
        config::{new_default_cell_collector, CKB_RPC_TIMEOUT},
        contracts::{get_cell_deps_sync, get_script_by_contract, Contract},
        invariants::{
            mul_epoch_fraction, verify_settlement_template, CheckedTx,
            SettlementTxInvariantContext, TxInvariantViolation,
        },
        settlement::{
            classify_settlement_transition, valid_v2_commitment_args, Htlc, SettlementTransition,
            SettlementWitness, Unlock,
        },
        signer::LocalSigner,
        sweeper::{SweeperMessage, SweeperStore},
        CkbConfig,
    },
    fiber::channel::XUDT_COMPATIBLE_WITNESS,
    fiber::onchain_tlc_reconcile::{
        tracked_settlement_tlcs, verify_and_select_settlement_data_with_superseded,
        OnChainTlcSettlement, TrackedSettlementTlc,
    },
    now_timestamp_as_millis_u64,
    tasks::TaskTrackerWithCancellation,
    utils::{
        actor::ActorHandleLogGuard,
        arithmetic::{
            checked_add_u64, checked_mul_u64, checked_sub_u64, checked_sub_usize, ArithmeticError,
        },
    },
    watchtower::{
        channel_data_funding_tx_lock, channel_data_local_settlement_pubkey_hash,
        channel_data_x_only_aggregated_pubkey,
    },
};
use fiber_types::{
    settlement_data_to_witness, settlement_tlc_to_witness, ChannelData, ChannelFeatures, Hash256,
    HashAlgorithm, NodeId, Privkey, RevocationData, SettlementData, SettlementTlc,
    WatchChannelKeys,
};

use super::{WatchtowerSignOutcome, WatchtowerSigner, WatchtowerStore};

pub const DEFAULT_WATCHTOWER_CHECK_INTERVAL_SECONDS: u64 = 60;

pub struct WatchtowerActor<S> {
    signing_events: crate::signing::SigningEvents,
    store: S,
    checks: TaskTrackerWithCancellation,
    sweeper: Option<ActorRef<SweeperMessage>>,
    sweeper_store: Option<Arc<dyn SweeperStore + Send + Sync>>,
}

const ACTOR_HANDLE_WARN_THRESHOLD_MS: u64 = 15_000;

fn tx_size_with_extra_inputs(
    tx_builder: &TransactionBuilder,
    extra_inputs: u64,
) -> Result<u64, Box<dyn std::error::Error>> {
    let tx_size = u64::try_from(tx_builder.clone().build().data().serialized_size_in_block())
        .map_err(|_| ArithmeticError::new("transaction size does not fit into u64"))?;
    let extra_size = checked_mul_u64(
        CellInput::TOTAL_SIZE as u64,
        extra_inputs,
        "extra input size",
    )?;
    checked_add_u64(tx_size, extra_size, "transaction size")
        .map_err(|error| Box::new(error) as Box<dyn std::error::Error>)
}

pub(crate) fn build_settlement_transaction(
    tx_builder: TransactionBuilder,
    witness_for_commitment_cell: Vec<u8>,
    placeholder_witness_for_change: WitnessArgs,
) -> TransactionBuilder {
    tx_builder
        .witness(witness_for_commitment_cell.pack())
        .witness(placeholder_witness_for_change.as_bytes().pack())
}

impl<S: WatchtowerStore> WatchtowerActor<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            checks: TaskTrackerWithCancellation::new(),
            signing_events: Default::default(),
            sweeper: None,
            sweeper_store: None,
        }
    }

    /// Allow the runtime owner to drain blocking checks before stopping Tokio.
    pub fn with_check_tasks(mut self, checks: TaskTrackerWithCancellation) -> Self {
        self.checks = checks;
        self
    }

    /// Share the application's signing events with RPC subscribers.
    pub fn with_signing_events(mut self, events: crate::signing::SigningEvents) -> Self {
        self.signing_events = events;
        self
    }

    /// Attach the CPFP sweeper actor and its store so locally signed watchtower transactions
    /// are automatically tracked and bumped when unconfirmed.
    pub fn with_sweeper(
        mut self,
        sweeper: ActorRef<SweeperMessage>,
        sweeper_store: Arc<dyn SweeperStore + Send + Sync>,
    ) -> Self {
        self.sweeper = Some(sweeper);
        self.sweeper_store = Some(sweeper_store);
        self
    }
}

#[derive(AsRefStr, Debug)]
pub enum WatchtowerMessage {
    CreateChannel(
        Hash256,
        Option<Script>,
        WatchChannelKeys,
        SettlementData,
        ChannelFeatures,
    ),
    RemoveChannel(Hash256),
    UpdateRevocation(Hash256, RevocationData, SettlementData),
    UpdatePendingRemoteSettlement(Hash256, u64, SettlementData),
    UpdateLocalSettlement(Hash256, SettlementData),
    CreatePreimage(Hash256, Hash256),
    RemovePreimage(Hash256),
    PeriodicCheck,
}

pub struct WatchtowerState {
    config: CkbConfig,
    signer: LocalSigner,
    /// is periodic check running
    periodic_check_running: Arc<AtomicBool>,
}

#[async_trait::async_trait]
impl<S> Actor for WatchtowerActor<S>
where
    S: WatchtowerStore + Send + Sync + Clone + 'static,
{
    type Msg = WatchtowerMessage;
    type State = WatchtowerState;
    type Arguments = CkbConfig;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        config: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let secret_key = config.read_secret_key()?;
        let signer = LocalSigner::new(secret_key);
        Ok(Self::State {
            config,
            signer,
            periodic_check_running: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "WatchtowerActor",
            message.as_ref().to_string(),
            "fiber.watchtower_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            WatchtowerMessage::CreateChannel(
                channel_id,
                funding_udt_type_script,
                keys,
                settlement_data,
                channel_features,
            ) => {
                let signing_scope = self.signing_events.watchtower(&NodeId::local());
                let signing_update = signing_scope.prepare_created(channel_id);
                if self.store.insert_watch_channel(
                    NodeId::local(),
                    channel_id,
                    funding_udt_type_script,
                    keys,
                    settlement_data,
                    channel_features,
                ) {
                    signing_update.publish();
                }
            }

            WatchtowerMessage::RemoveChannel(channel_id) => {
                let signing_scope = self.signing_events.watchtower(&NodeId::local());
                let signing_update = signing_scope.prepare_removed(channel_id);
                if self.store.remove_watch_channel(NodeId::local(), channel_id) {
                    signing_update.publish();
                }
            }
            WatchtowerMessage::UpdateRevocation(
                channel_id,
                revocation_data,
                remote_settlement_data,
            ) => self.store.update_revocation(
                NodeId::local(),
                channel_id,
                revocation_data,
                remote_settlement_data,
            ),
            WatchtowerMessage::UpdatePendingRemoteSettlement(
                channel_id,
                number,
                pending_remote_settlement_data,
            ) => {
                if let Err(error) = self.store.update_pending_remote_settlement(
                    NodeId::local(),
                    channel_id,
                    number,
                    pending_remote_settlement_data,
                ) {
                    error!(%channel_id, %error, "Failed to retain remote settlement");
                }
            }
            WatchtowerMessage::UpdateLocalSettlement(channel_id, local_settlement_data) => self
                .store
                .update_local_settlement(NodeId::local(), channel_id, local_settlement_data),
            WatchtowerMessage::CreatePreimage(payment_hash, preimage) => {
                if HashAlgorithm::supported_algorithms()
                    .iter()
                    .any(|algorithm| payment_hash == algorithm.hash(preimage).into())
                {
                    self.store
                        .insert_watch_preimage(NodeId::local(), payment_hash, preimage);
                } else {
                    tracing::error!("CreatePreimage with wrong preimage, payment_hash: {payment_hash:?} preimage: {preimage:?}");
                }
            }
            WatchtowerMessage::RemovePreimage(payment_hash) => self
                .store
                .remove_watch_preimage(NodeId::local(), payment_hash),
            WatchtowerMessage::PeriodicCheck => {
                // Check if a periodic check is already running
                if state
                    .periodic_check_running
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                    .is_err()
                {
                    info!("PeriodicCheck is already running, skipping this check");
                    return Ok(());
                }
                self.spawn_periodic_check(state);
            }
        }
        Ok(())
    }
}

impl<S: WatchtowerStore + Send + Sync + Clone + 'static> WatchtowerActor<S> {
    fn spawn_periodic_check(&self, state: &WatchtowerState) -> tokio::task::JoinHandle<()> {
        let events = self.signing_events.clone();
        let store = self.store.clone();
        let rpc_url = state.config.rpc_url.clone();
        let configured_fee_rate = state.config.watchtower_fee_rate;
        let max_fee_rate = state.config.sweeper_max_fee_rate;
        let sweeper = self.sweeper.clone();
        let sweeper_store = self.sweeper_store.clone();
        let guard = PeriodicCheckGuard(state.periodic_check_running.clone());
        let signer = state.signer.clone();
        self.checks.spawn_blocking(move |cancellation| {
            let _guard = guard;
            info!("PeriodicCheck started");
            let start = now_timestamp_as_millis_u64();
            run_periodic_check(
                &events,
                store,
                signer,
                rpc_url,
                cancellation,
                configured_fee_rate,
                max_fee_rate,
                sweeper,
                sweeper_store,
            );
            let elapsed = now_timestamp_as_millis_u64().saturating_sub(start);
            info!("PeriodicCheck finished elapsed: {}ms", elapsed);
        })
    }
}

/// RAII guard to ensure `periodic_check_running` is reset even if the task panics
struct PeriodicCheckGuard(Arc<AtomicBool>);

impl Drop for PeriodicCheckGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn clamp_watchtower_fee_rate(
    configured_fee_rate: u64,
    pool_min_fee_rate: u64,
    max_fee_rate: u64,
) -> (u64, u64) {
    let base = configured_fee_rate.max(1);
    let ceiling = max_fee_rate.max(base);
    (base.max(pool_min_fee_rate).min(ceiling), ceiling)
}

const FALLBACK_MIN_POOL_FEE_RATE: u64 = 1_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WatchtowerFeeParams {
    pub(crate) fee_rate: u64,
    pub(crate) min_pool_fee_rate: u64,
    pub(crate) min_rbf_rate: u64,
    pub(crate) max_fee_rate: u64,
}

/// Resolve the initial fee rate (shannons/KB) for watchtower transactions by taking
/// `max(configured_fee_rate, tx_pool_info.min_fee_rate)` clamped to `max(configured_fee_rate, max_fee_rate)`.
fn resolve_watchtower_fee_params(
    ckb_client: &CkbRpcClient,
    configured_fee_rate: u64,
    max_fee_rate: u64,
) -> WatchtowerFeeParams {
    let base = configured_fee_rate.max(1);
    match ckb_client.tx_pool_info() {
        Ok(info) => {
            let pool_min = info.min_fee_rate.value();
            let min_rbf_rate = pool_min.max(info.min_rbf_rate.value());
            let (resolved, ceiling) =
                clamp_watchtower_fee_rate(configured_fee_rate, pool_min, max_fee_rate);
            if pool_min > ceiling {
                warn!(
                    pool_min_fee_rate = pool_min,
                    fee_ceiling = ceiling,
                    "CKB tx_pool_info min_fee_rate exceeds watchtower fee ceiling; clamping"
                );
            }
            WatchtowerFeeParams {
                fee_rate: resolved,
                min_pool_fee_rate: pool_min,
                min_rbf_rate,
                max_fee_rate: ceiling,
            }
        }
        Err(err) => {
            let ceiling = max_fee_rate.max(base);
            tracing::debug!(
                "Failed to query CKB tx_pool_info for watchtower fee rate; using configured {base}: {err:?}"
            );
            WatchtowerFeeParams {
                fee_rate: base,
                min_pool_fee_rate: FALLBACK_MIN_POOL_FEE_RATE,
                min_rbf_rate: FALLBACK_MIN_POOL_FEE_RATE,
                max_fee_rate: ceiling,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TxPoolEntryInfo {
    status: Status,
    fee: Option<u64>,
    min_replace_fee: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InFlightConflict {
    parent_fee: u64,
    parent_size: u64,
    parent_min_replace_fee: Option<u64>,
    active_children: Vec<(u64, u64)>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RevocationRbfContext {
    min_pool_fee_rate: u64,
    min_rbf_rate: u64,
    max_fee_rate: u64,
    conflicts: Vec<InFlightConflict>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RevocationRbfLookupResult {
    context: RevocationRbfContext,
    had_rpc_error: bool,
}

/// Returns all non-revocation sweeper targets spending `commitment_outpoint`, including both
/// active (`suppressed == false`) and previously suppressed (`suppressed == true`) settlements,
/// so revocation RBF calculation stays accurate across retries and node restarts.
fn obsolete_settlement_targets(
    store: &(dyn SweeperStore + Send + Sync),
    commitment_outpoint: &OutPoint,
) -> Vec<crate::ckb::BumpTarget> {
    store
        .find_bump_targets_by_tracked_input(commitment_outpoint)
        .into_iter()
        .filter(|target| !target.is_revocation)
        .collect()
}

fn suppress_obsolete_settlements(
    sweeper: Option<&ActorRef<SweeperMessage>>,
    sweeper_store: Option<&(dyn SweeperStore + Send + Sync)>,
    commitment_outpoint: &OutPoint,
    obsolete_settlements: &[crate::ckb::BumpTarget],
) {
    if obsolete_settlements.is_empty() {
        return;
    }
    if let Some(sweeper) = sweeper {
        let _ = sweeper.send_message(SweeperMessage::SuppressTrackedInput(
            commitment_outpoint.clone(),
        ));
    } else if let Some(store) = sweeper_store {
        for target in obsolete_settlements {
            if !target.suppressed {
                let mut suppressed = target.clone();
                suppressed.suppressed = true;
                store.insert_bump_target(suppressed);
            }
        }
    }
}

fn remove_suppressed_settlements(
    sweeper: Option<&ActorRef<SweeperMessage>>,
    sweeper_store: Option<&(dyn SweeperStore + Send + Sync)>,
    commitment_outpoint: &OutPoint,
    has_obsolete_settlements: bool,
) {
    if !has_obsolete_settlements {
        return;
    }
    if let Some(sweeper) = sweeper {
        let _ = sweeper.send_message(SweeperMessage::RemoveSuppressedTrackedInput(
            commitment_outpoint.clone(),
        ));
    } else if let Some(store) = sweeper_store {
        for target in obsolete_settlement_targets(store, commitment_outpoint) {
            if target.suppressed {
                store.delete_bump_target(&target.parent_tx_hash);
            }
        }
    }
}

fn collect_revocation_rbf_context_with_lookup(
    targets: &[crate::ckb::BumpTarget],
    min_pool_fee_rate: u64,
    min_rbf_rate: u64,
    max_fee_rate: u64,
    mut get_tx: impl FnMut(&Hash256) -> Result<Option<TxPoolEntryInfo>, ()>,
) -> RevocationRbfLookupResult {
    let mut conflicts = Vec::new();
    let mut had_rpc_error = false;
    for target in targets {
        let (parent_fee, parent_min_replace_fee, check_children) =
            match get_tx(&target.parent_tx_hash) {
                Ok(Some(info)) if matches!(info.status, Status::Pending | Status::Proposed) => (
                    info.fee.or(target.parent_fee).unwrap_or(0),
                    info.min_replace_fee,
                    true,
                ),
                Ok(_) => continue,
                Err(()) => {
                    had_rpc_error = true;
                    // Conservative fallback on transient RPC lookup failure: assume the tracked
                    // settlement and its child may still be in the mempool so we do not underpay.
                    (target.parent_fee.unwrap_or(0), None, false)
                }
            };

        let mut active_children = Vec::new();
        let mut seen_children = HashSet::new();
        let mut uncertain_child: Option<(u64, u64)> = None;
        for child in target
            .current_child
            .iter()
            .chain(target.pending_child.iter())
        {
            if !seen_children.insert(child.tx_hash) {
                continue;
            }
            if !check_children {
                // Only one child can spend the settlement's bump output in the mempool at once;
                // take the highest-fee tracked child on fallback rather than double-counting both slots.
                if uncertain_child.is_none_or(|(fee, _)| child.fee > fee) {
                    uncertain_child = Some((child.fee, child.size.max(1)));
                }
                continue;
            }
            match get_tx(&child.tx_hash) {
                Ok(Some(child_info))
                    if matches!(child_info.status, Status::Pending | Status::Proposed) =>
                {
                    let child_fee = child_info.fee.unwrap_or(child.fee);
                    active_children.push((child_fee, child.size.max(1)));
                }
                Ok(_) => {}
                Err(()) => {
                    had_rpc_error = true;
                    if uncertain_child.is_none_or(|(fee, _)| child.fee > fee) {
                        uncertain_child = Some((child.fee, child.size.max(1)));
                    }
                }
            }
        }
        if active_children.is_empty() {
            if let Some(child) = uncertain_child {
                active_children.push(child);
            }
        }

        conflicts.push(InFlightConflict {
            parent_fee,
            parent_size: target.parent_size.max(1),
            parent_min_replace_fee,
            active_children,
        });
    }

    RevocationRbfLookupResult {
        context: RevocationRbfContext {
            min_pool_fee_rate,
            min_rbf_rate,
            max_fee_rate,
            conflicts,
        },
        had_rpc_error,
    }
}

fn collect_revocation_rbf_context(
    targets: &[crate::ckb::BumpTarget],
    ckb_client: &CkbRpcClient,
    min_pool_fee_rate: u64,
    min_rbf_rate: u64,
    max_fee_rate: u64,
) -> RevocationRbfLookupResult {
    collect_revocation_rbf_context_with_lookup(
        targets,
        min_pool_fee_rate,
        min_rbf_rate,
        max_fee_rate,
        |tx_hash| {
            ckb_client
                .get_transaction((*tx_hash).into())
                .map(|opt| {
                    opt.map(|resp| TxPoolEntryInfo {
                        status: resp.tx_status.status,
                        fee: resp.fee.map(|f| f.value()),
                        min_replace_fee: resp.min_replace_fee.map(|f| f.value()),
                    })
                })
                .map_err(|_| ())
        },
    )
}

fn compute_revocation_fee(
    base_fee_rate: u64,
    tx_size: u64,
    rbf: Option<&RevocationRbfContext>,
) -> Result<u64, Box<dyn std::error::Error>> {
    let base_fee = FeeCalculator::new(base_fee_rate).fee(tx_size);
    let Some(rbf) = rbf else {
        return Ok(base_fee);
    };
    if rbf.conflicts.is_empty() {
        return Ok(base_fee);
    }

    let fee_ceiling_rate = rbf.max_fee_rate.max(base_fee_rate);
    let max_fee = FeeCalculator::new(fee_ceiling_rate).fee(tx_size);
    let tx_size_128 = u128::from(tx_size);
    let min_rbf_rate = u128::from(rbf.min_rbf_rate.max(rbf.min_pool_fee_rate));
    let pool_increment = min_rbf_rate.saturating_mul(tx_size_128).div_ceil(1_000);
    let mut required_fee = u128::from(base_fee);

    for conflict in &rbf.conflicts {
        let parent_fee = u128::from(conflict.parent_fee);
        let parent_size = u128::from(conflict.parent_size.max(1));

        // CKB RBF rule 1 (fee rate against direct conflict):
        // new_fee * parent_size > parent_fee * tx_size
        let parent_rate_min = parent_fee
            .saturating_mul(tx_size_128)
            .checked_div(parent_size)
            .unwrap_or(0)
            .saturating_add(1);
        required_fee = required_fee.max(parent_rate_min);

        let mut conflict_total_fee = parent_fee;
        let mut conflict_total_size = parent_size;
        for &(child_fee, child_size) in &conflict.active_children {
            conflict_total_fee = conflict_total_fee.saturating_add(u128::from(child_fee));
            conflict_total_size = conflict_total_size.saturating_add(u128::from(child_size.max(1)));
        }

        // CKB RBF rule 2 (absolute fee increment over all evicted txs):
        // new_fee >= sum(conflict_fees) + ceil(min_rbf_rate * tx_size / 1000)
        let pkg_increment_min = conflict_total_fee.saturating_add(pool_increment);
        required_fee = required_fee.max(pkg_increment_min);

        // Strictly beat the combined package fee rate as well.
        let pkg_rate_min = conflict_total_fee
            .saturating_mul(tx_size_128)
            .checked_div(conflict_total_size)
            .unwrap_or(0)
            .saturating_add(1);
        required_fee = required_fee.max(pkg_rate_min);

        // Honor CKB's reported `min_replace_fee` on the conflicting parent tx (which includes
        // all in-mempool descendants), adjusting with `min_rbf_rate` (ceiling division) when the
        // revocation tx is larger than parent.
        if let Some(mrf) = conflict.parent_min_replace_fee {
            let extra_size = tx_size.saturating_sub(conflict.parent_size);
            let extra_fee = min_rbf_rate
                .saturating_mul(u128::from(extra_size))
                .div_ceil(1_000);
            let mrf_adjusted = u128::from(mrf).saturating_add(extra_fee);
            required_fee = required_fee.max(mrf_adjusted);
        }
    }

    if required_fee > u128::from(max_fee) {
        return Err(anyhow!(
            "required revocation RBF fee {} exceeds max fee {} at ceiling rate {}",
            required_fee,
            max_fee,
            fee_ceiling_rate
        )
        .into());
    }

    u64::try_from(required_fee).map_err(|_| {
        Box::new(ArithmeticError::new(
            "revocation fee does not fit into u64".to_string(),
        )) as Box<dyn std::error::Error>
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalSendTxErrorAction {
    /// Transaction is confirmed in mempool (-1107 or Pending/Proposed); keep cell holds and register with sweeper.
    HoldAndRegisterSweeperConfirmed,
    /// Transaction status could not be determined (RPC error on status check); keep cell holds and
    /// register with sweeper, while retaining suppressed settlement targets for RBF retry.
    HoldAndRegisterSweeperAmbiguous,
    /// Transaction is already committed on-chain; keep cell holds for this round without sweeper.
    HoldOnly,
    /// Transaction was definitively rejected or confirmed absent from CKB; release cell holds.
    ReleaseHold,
}

fn should_remove_suppressed_settlements_after_send_error(action: LocalSendTxErrorAction) -> bool {
    matches!(
        action,
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed | LocalSendTxErrorAction::HoldOnly
    )
}

fn classify_local_send_tx_error(
    err: &ckb_sdk::RpcError,
    get_tx_status: impl FnOnce() -> Result<Option<Status>, ()>,
) -> LocalSendTxErrorAction {
    if matches!(err, ckb_sdk::RpcError::Rpc(e) if e.code.code() == -1107) {
        return LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed;
    }
    if is_definitive_send_tx_rpc_rejection(err) {
        return LocalSendTxErrorAction::ReleaseHold;
    }
    match get_tx_status() {
        Ok(None) | Ok(Some(Status::Rejected | Status::Unknown)) => {
            LocalSendTxErrorAction::ReleaseHold
        }
        Ok(Some(Status::Committed)) => LocalSendTxErrorAction::HoldOnly,
        Ok(Some(Status::Pending | Status::Proposed)) => {
            LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed
        }
        Err(()) => LocalSendTxErrorAction::HoldAndRegisterSweeperAmbiguous,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_local_send_tx_error_with_lookup(
    tx: &TransactionView,
    err: &ckb_sdk::RpcError,
    cell_collector: &mut dyn CellCollector,
    sweeper: Option<&ActorRef<SweeperMessage>>,
    commitment_outpoint: OutPoint,
    is_revocation: bool,
    get_tx_status: impl FnOnce() -> Result<Option<Status>, ()>,
) -> LocalSendTxErrorAction {
    let tx_hash: ckb_types::H256 = tx.hash().unpack();
    let action = classify_local_send_tx_error(err, get_tx_status);
    let tx_kind = if is_revocation {
        "Revocation"
    } else {
        "Settlement"
    };
    match action {
        LocalSendTxErrorAction::HoldAndRegisterSweeperConfirmed => {
            if matches!(err, ckb_sdk::RpcError::Rpc(e) if e.code.code() == -1107) {
                tracing::debug!("{tx_kind} tx {tx_hash:#x} already in mempool");
            } else {
                info!(
                    tx_hash = %tx_hash,
                    error = ?err,
                    "{tx_kind} tx broadcast returned error but tx is confirmed in mempool; keeping cell holds and registering with sweeper"
                );
            }
            hold_sent(tx, cell_collector);
            if let Some(sweeper) = sweeper {
                let _ = sweeper.send_message(SweeperMessage::RegisterParentTx {
                    tx: tx.clone(),
                    parent_fee: None,
                    tracked_input: Some(commitment_outpoint),
                    is_revocation,
                });
            }
        }
        LocalSendTxErrorAction::HoldAndRegisterSweeperAmbiguous => {
            warn!(
                tx_hash = %tx_hash,
                error = ?err,
                "{tx_kind} tx broadcast returned ambiguous error and tx may be in mempool; keeping cell holds and registering with sweeper"
            );
            hold_sent(tx, cell_collector);
            if let Some(sweeper) = sweeper {
                let _ = sweeper.send_message(SweeperMessage::RegisterParentTx {
                    tx: tx.clone(),
                    parent_fee: None,
                    tracked_input: Some(commitment_outpoint),
                    is_revocation,
                });
            }
        }
        LocalSendTxErrorAction::HoldOnly => {
            info!(
                tx_hash = %tx_hash,
                "{tx_kind} tx already committed on-chain after send error; keeping cell holds for this round"
            );
            hold_sent(tx, cell_collector);
        }
        LocalSendTxErrorAction::ReleaseHold => {
            release_watchtower_cells(tx.input_pts_iter(), cell_collector);
        }
    }
    action
}

#[allow(clippy::too_many_arguments)]
fn handle_local_send_tx_error(
    tx: &TransactionView,
    err: &ckb_sdk::RpcError,
    cell_collector: &mut dyn CellCollector,
    ckb_client: &CkbRpcClient,
    sweeper: Option<&ActorRef<SweeperMessage>>,
    commitment_outpoint: OutPoint,
    is_revocation: bool,
) -> LocalSendTxErrorAction {
    let tx_hash: ckb_types::H256 = tx.hash().unpack();
    handle_local_send_tx_error_with_lookup(
        tx,
        err,
        cell_collector,
        sweeper,
        commitment_outpoint,
        is_revocation,
        || {
            ckb_client
                .get_transaction(tx_hash)
                .map(|opt| opt.map(|resp| resp.tx_status.status))
                .map_err(|_| ())
        },
    )
}

fn matching_in_flight_watchtower_targets(
    store: &(dyn SweeperStore + Send + Sync),
    commitment_outpoint: &OutPoint,
    for_revocation: bool,
) -> Vec<crate::ckb::BumpTarget> {
    store
        .find_bump_targets_by_tracked_input(commitment_outpoint)
        .into_iter()
        .filter(|target| !for_revocation || target.is_revocation)
        .collect()
}

/// Check whether the sweeper is already tracking an in-flight parent tx for `commitment_outpoint`
/// that is still `Pending` or `Proposed` in the CKB mempool (or, for settlement, a suppressed
/// target that is already being superseded by a revocation).
///
/// When `for_revocation` is `true`, only an in-flight revocation tx suppresses rebuilding so a
/// pending settlement can never block a higher-priority revocation claim.
fn has_active_in_flight_watchtower_tx(
    sweeper_store: Option<&(dyn SweeperStore + Send + Sync)>,
    ckb_client: &CkbRpcClient,
    commitment_outpoint: &OutPoint,
    for_revocation: bool,
) -> bool {
    let Some(store) = sweeper_store else {
        return false;
    };
    matching_in_flight_watchtower_targets(store, commitment_outpoint, for_revocation)
        .into_iter()
        .any(|target| {
            (!for_revocation && target.suppressed)
                || matches!(
                    ckb_client.get_transaction(target.parent_tx_hash.into()),
                    Ok(Some(res))
                        if matches!(res.tx_status.status, Status::Pending | Status::Proposed)
                )
        })
}

#[allow(clippy::too_many_arguments)]
fn run_periodic_check<S>(
    events: &crate::signing::SigningEvents,
    store: S,
    signer: LocalSigner,
    rpc_url: String,
    cancellation: &CancellationToken,
    configured_fee_rate: u64,
    max_fee_rate: u64,
    sweeper: Option<ActorRef<SweeperMessage>>,
    sweeper_store: Option<Arc<dyn SweeperStore + Send + Sync>>,
) where
    S: WatchtowerStore + Send + Sync + 'static,
{
    // Each cell it picks is held at once, so an opening cannot pick it meanwhile (`held_cells`).
    let mut cell_collector = crate::ckb::held_cells::TakingCollector::new(
        new_default_cell_collector(&rpc_url),
        crate::ckb::held_cells::Taker::Watchtower,
        rpc_url.clone(),
    );
    let channels = store.get_watch_channels_with_nodes();
    if cancellation.is_cancelled() {
        return;
    }
    let now_ms = crate::now_timestamp_as_millis_u64();
    // Not the cells an opening put in its funding, nor those of this watchtower's own
    // transactions still in the pool (`held_cells`).
    if let Err(err) = crate::ckb::held_cells::lock_held(&mut cell_collector, now_ms) {
        error!("Failed to lock held cells: {:?}", err);
    }

    // One client for the round: building one loads the TLS root store, about 6 ms of CPU, and it
    // was built for every watched channel.
    let ckb_client = CkbRpcClient::with_builder(&rpc_url, |builder| {
        builder.timeout(CKB_RPC_TIMEOUT).no_proxy()
    })
    .expect("create ckb rpc client should not fail");
    let fee_params = resolve_watchtower_fee_params(&ckb_client, configured_fee_rate, max_fee_rate);
    for (channel_node_id, channel_data) in channels {
        if cancellation.is_cancelled() {
            break;
        }
        let channel_id = channel_data.channel_id;
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            check_watch_channel(
                events,
                &store,
                &signer,
                &ckb_client,
                &mut cell_collector,
                channel_node_id,
                channel_data,
                now_ms,
                cancellation,
                fee_params,
                sweeper.as_ref(),
                sweeper_store.as_deref(),
            );
        }));
        if let Err(payload) = result {
            let msg = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("<non-string panic>");
            error!(
                channel_id = %channel_id,
                "Watchtower periodic check panicked while processing channel: {}",
                msg
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn check_watch_channel<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    signer: &LocalSigner,
    ckb_client: &CkbRpcClient,
    cell_collector: &mut impl CellCollector,
    channel_node_id: NodeId,
    channel_data: ChannelData,
    now_ms: u64,
    cancellation: &CancellationToken,
    fee_params: WatchtowerFeeParams,
    sweeper: Option<&ActorRef<SweeperMessage>>,
    sweeper_store: Option<&(dyn SweeperStore + Send + Sync)>,
) {
    let funding_tx = crate::ckb::client::find_first_input_tx_hash(
        ckb_client,
        &channel_data_funding_tx_lock(&channel_data),
        cancellation,
    );
    // An interrupted lookup is not evidence that funding is unspent or that
    // pending signing requests should expire.
    if cancellation.is_cancelled() {
        return;
    }
    let tx_hash = match funding_tx {
        Ok(Some(tx_hash)) => tx_hash,
        Ok(None) => {
            // Channel funding tx is not yet indexed as spent; reconcile any confirmed signed
            // receipts before expiring stale external requests (e.g. if indexer is rebuilding
            // after a restart past TTL). Zero RPCs when no requests are active.
            reconcile_and_expire_external_signing_requests(
                events,
                ckb_client,
                store,
                &channel_node_id,
                &channel_data.channel_id,
                &HashSet::new(),
                now_ms,
            );
            return;
        }
        Err(err) => {
            error!("Failed to get transactions: {:?}", err);
            expire_channel_pending_external_signing_requests(
                events,
                store,
                &channel_node_id,
                &channel_data.channel_id,
                now_ms,
            );
            return;
        }
    };
    let transaction = ckb_client.get_transaction(tx_hash.clone());
    if cancellation.is_cancelled() {
        return;
    }
    match transaction {
        Ok(Some(tx_with_status)) => {
            if tx_with_status.tx_status.status != Status::Committed {
                error!(
                    "Cannot find the commitment tx: {:?}, status is {:?}, maybe ckb indexer bug?",
                    tx_with_status.tx_status.status, tx_hash
                );
                expire_channel_pending_external_signing_requests(
                    events,
                    store,
                    &channel_node_id,
                    &channel_data.channel_id,
                    now_ms,
                );
                return;
            }

            let Some(first_commitment_block_number) = tx_with_status
                .tx_status
                .block_number
                .as_ref()
                .map(|block_number| block_number.value())
            else {
                error!(
                    "Cannot find the commitment tx block number: {:?}, maybe ckb indexer bug?",
                    tx_hash
                );
                expire_channel_pending_external_signing_requests(
                    events,
                    store,
                    &channel_node_id,
                    &channel_data.channel_id,
                    now_ms,
                );
                return;
            };

            if let Some(tx) = tx_with_status.transaction {
                match tx.inner {
                    Either::Left(tx) => {
                        let tx: Transaction = tx.inner.into();
                        if tx.raw().outputs().len() == 1 {
                            let first_commitment_tx_out_point = OutPoint::new(tx.calc_tx_hash(), 0);
                            let output = tx.raw().outputs().get(0).expect("get output 0 of tx");
                            let output_data = tx.raw().outputs_data().get(0).unwrap_or_default();
                            let commitment_lock = output.lock();
                            let lock_args = commitment_lock.args().raw_data();
                            if !valid_v2_commitment_args(&lock_args)
                                || commitment_lock
                                    != get_script_by_contract(Contract::CommitmentLock, &lock_args)
                            {
                                warn!(%channel_data.channel_id, "ignoring non-V2 commitment output");
                                return;
                            }
                            let pub_key_hash: [u8; 20] =
                                lock_args[0..20].try_into().expect("checked length");
                            let commitment_number = u64::from_be_bytes(
                                lock_args[28..36].try_into().expect("u64 from slice"),
                            );

                            let x_only_aggregated_pubkey =
                                channel_data_x_only_aggregated_pubkey(&channel_data, false);
                            if blake160(&x_only_aggregated_pubkey).0 == pub_key_hash {
                                match channel_data.revocation_data.clone() {
                                    Some(revocation_data)
                                        if revocation_data.commitment_number
                                            >= commitment_number =>
                                    {
                                        retire_external_signing_requests_on_revocation(
                                            events,
                                            ckb_client,
                                            store,
                                            &channel_node_id,
                                            &channel_data.channel_id,
                                            &first_commitment_tx_out_point,
                                            now_ms,
                                        );
                                        match ckb_client.get_live_cell(
                                            first_commitment_tx_out_point.clone().into(),
                                            false,
                                        ) {
                                            Ok(cell_with_status) => {
                                                if cell_with_status.status == "live" {
                                                    if has_active_in_flight_watchtower_tx(
                                                        sweeper_store,
                                                        ckb_client,
                                                        &first_commitment_tx_out_point,
                                                        true,
                                                    ) {
                                                        let has_suppressed = sweeper_store
                                                            .is_some_and(|store| {
                                                                obsolete_settlement_targets(
                                                                    store,
                                                                    &first_commitment_tx_out_point,
                                                                )
                                                                .iter()
                                                                .any(|t| t.suppressed)
                                                            });
                                                        remove_suppressed_settlements(
                                                            sweeper,
                                                            sweeper_store,
                                                            &first_commitment_tx_out_point,
                                                            has_suppressed,
                                                        );
                                                        tracing::debug!(
                                                            channel_id = %channel_data.channel_id,
                                                            "Revocation tx already in mempool for commitment cell; delegating fee bumping to sweeper"
                                                        );
                                                        return;
                                                    }
                                                    let commitment_cell_capacity: u64 =
                                                        cell_with_status
                                                            .cell
                                                            .as_ref()
                                                            .map(|cell| {
                                                                cell.output.capacity.value()
                                                            })
                                                            .unwrap_or_else(|| {
                                                                output.capacity().unpack()
                                                            });
                                                    let obsolete_settlements = sweeper_store
                                                        .map(|store| {
                                                            obsolete_settlement_targets(
                                                                store,
                                                                &first_commitment_tx_out_point,
                                                            )
                                                        })
                                                        .unwrap_or_default();
                                                    let mut has_obsolete_settlements =
                                                        !obsolete_settlements.is_empty();
                                                    suppress_obsolete_settlements(
                                                        sweeper,
                                                        sweeper_store,
                                                        &first_commitment_tx_out_point,
                                                        &obsolete_settlements,
                                                    );
                                                    let rbf_context = if !has_obsolete_settlements {
                                                        None
                                                    } else {
                                                        let lookup = collect_revocation_rbf_context(
                                                            &obsolete_settlements,
                                                            ckb_client,
                                                            fee_params.min_pool_fee_rate,
                                                            fee_params.min_rbf_rate,
                                                            fee_params.max_fee_rate,
                                                        );
                                                        if lookup.context.conflicts.is_empty()
                                                            && !lookup.had_rpc_error
                                                        {
                                                            remove_suppressed_settlements(
                                                                sweeper,
                                                                sweeper_store,
                                                                &first_commitment_tx_out_point,
                                                                true,
                                                            );
                                                            has_obsolete_settlements = false;
                                                            None
                                                        } else {
                                                            Some(lookup.context)
                                                        }
                                                    };
                                                    warn!("Found an old version commitment tx submitted by remote: {:#x}", tx.calc_tx_hash());
                                                    let stored_commitment_number =
                                                        revocation_data.commitment_number;
                                                    let output_data_len = revocation_data
                                                        .output_data
                                                        .raw_data()
                                                        .len();
                                                    match build_revocation_tx(
                                                        first_commitment_tx_out_point.clone(),
                                                        commitment_cell_capacity,
                                                        revocation_data,
                                                        x_only_aggregated_pubkey,
                                                        signer,
                                                        cell_collector,
                                                        fee_params.fee_rate,
                                                        rbf_context.as_ref(),
                                                    ) {
                                                        Ok(checked_tx) => {
                                                            let tx = checked_tx.as_tx();
                                                            match send_checked_transaction(
                                                                ckb_client,
                                                                &checked_tx,
                                                            ) {
                                                                Ok(tx_hash) => {
                                                                    info!("Revocation tx: {:?} sent, tx_hash: {:?}", tx, tx_hash);
                                                                    remove_suppressed_settlements(
                                                                        sweeper,
                                                                        sweeper_store,
                                                                        &first_commitment_tx_out_point,
                                                                        has_obsolete_settlements,
                                                                    );
                                                                    hold_sent(tx, cell_collector);
                                                                    if let Some(sweeper) = sweeper {
                                                                        let _ = sweeper.send_message(SweeperMessage::RegisterParentTx {
                                                                            tx: tx.clone(),
                                                                            parent_fee: None,
                                                                            tracked_input: Some(first_commitment_tx_out_point),
                                                                            is_revocation: true,
                                                                        });
                                                                    }
                                                                }
                                                                Err(err) => {
                                                                    let action =
                                                                        handle_local_send_tx_error(
                                                                            tx,
                                                                            &err,
                                                                            cell_collector,
                                                                            ckb_client,
                                                                            sweeper,
                                                                            first_commitment_tx_out_point
                                                                                .clone(),
                                                                            true,
                                                                        );
                                                                    if should_remove_suppressed_settlements_after_send_error(action) {
                                                                        remove_suppressed_settlements(
                                                                            sweeper,
                                                                            sweeper_store,
                                                                            &first_commitment_tx_out_point,
                                                                            has_obsolete_settlements,
                                                                        );
                                                                    } else if action
                                                                        == LocalSendTxErrorAction::ReleaseHold
                                                                    {
                                                                        error!(
                                                                            channel_id = %channel_data.channel_id,
                                                                            stored_commitment_number,
                                                                            on_chain_commitment_number = commitment_number,
                                                                            output_data_len,
                                                                            "Failed to send revocation tx: {:?}, error: {:?}",
                                                                            tx,
                                                                            err
                                                                        );
                                                                    }
                                                                }
                                                            }
                                                        }
                                                        Err(err) => {
                                                            error!(
                                                                channel_id = %channel_data.channel_id,
                                                                stored_commitment_number,
                                                                on_chain_commitment_number = commitment_number,
                                                                output_data_len,
                                                                "Failed to build revocation tx: {:?}",
                                                                err
                                                            );
                                                        }
                                                    }
                                                }
                                            }
                                            Err(err) => {
                                                error!("Failed to get live cell: {:?}", err);
                                            }
                                        }
                                    }
                                    _ => {
                                        try_settle_commitment_tx(
                                            events,
                                            (output, output_data),
                                            first_commitment_tx_out_point,
                                            ckb_client,
                                            channel_data,
                                            true,
                                            signer,
                                            cell_collector,
                                            store,
                                            channel_node_id.clone(),
                                            first_commitment_block_number,
                                            cancellation,
                                            fee_params.fee_rate,
                                            sweeper,
                                            sweeper_store,
                                        );
                                    }
                                }
                            } else {
                                try_settle_commitment_tx(
                                    events,
                                    (output, output_data),
                                    first_commitment_tx_out_point,
                                    ckb_client,
                                    channel_data,
                                    false,
                                    signer,
                                    cell_collector,
                                    store,
                                    channel_node_id.clone(),
                                    first_commitment_block_number,
                                    cancellation,
                                    fee_params.fee_rate,
                                    sweeper,
                                    sweeper_store,
                                );
                            }
                        } else {
                            // there may be a race condition that PeriodicCheck is triggered before the remove_channel fn is called
                            // it's a close channel tx, ignore
                            reconcile_and_expire_external_signing_requests(
                                events,
                                ckb_client,
                                store,
                                &channel_node_id,
                                &channel_data.channel_id,
                                &HashSet::new(),
                                now_ms,
                            );
                        }
                    }
                    Either::Right(_tx) => {
                        // unreachable, ignore
                    }
                }
            } else {
                error!("Cannot find the commitment tx: {:?}, transaction is none, maybe ckb indexer bug?", tx_hash);
                expire_channel_pending_external_signing_requests(
                    events,
                    store,
                    &channel_node_id,
                    &channel_data.channel_id,
                    now_ms,
                );
            }
        }
        Ok(None) => {
            error!(
                "Cannot find the commitment tx: {:?}, maybe ckb indexer bug?",
                tx_hash
            );
            expire_channel_pending_external_signing_requests(
                events,
                store,
                &channel_node_id,
                &channel_data.channel_id,
                now_ms,
            );
        }
        Err(err) => {
            error!("Failed to get commitment tx: {:?}", err);
            expire_channel_pending_external_signing_requests(
                events,
                store,
                &channel_node_id,
                &channel_data.channel_id,
                now_ms,
            );
        }
    }
}

/// Maximum concurrent external signing requests (pending + signed) per channel.
const MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_PER_CHANNEL: usize = 4;
/// Maximum concurrent external signing requests (pending + signed) per node/tenant.
const MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_PER_NODE: usize = 16;
/// Maximum concurrent external signing requests (pending + signed) globally across all nodes.
const MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_GLOBAL: usize = 64;
/// Initial retry backoff (5 minutes) after an external watchtower request expires or fails broadcast.
const WATCHTOWER_EXPIRED_BACKOFF_BASE_MS: u64 = 5 * 60 * 1000;
/// Maximum retry backoff (60 minutes) after repeated expired or failed external requests.
const WATCHTOWER_EXPIRED_BACKOFF_MAX_MS: u64 = 2 * crate::ckb::held_cells::WATCHTOWER_HOLD_MS;

fn arm_external_retry_backoff(ext: &mut fiber_types::WatchtowerExternalSignerState, now_ms: u64) {
    ext.consecutive_expired_requests = ext.consecutive_expired_requests.saturating_add(1);
    let exp = ext.consecutive_expired_requests.saturating_sub(1).min(5);
    let backoff = WATCHTOWER_EXPIRED_BACKOFF_BASE_MS
        .saturating_mul(1u64 << exp)
        .min(WATCHTOWER_EXPIRED_BACKOFF_MAX_MS);
    ext.retry_after_ms = ext.retry_after_ms.max(now_ms.saturating_add(backoff));
}

trait ExpirableWatchtowerRequest {
    fn created_at_ms_mut(&mut self) -> &mut u64;
}

impl ExpirableWatchtowerRequest for fiber_types::PendingWatchtowerRequest {
    fn created_at_ms_mut(&mut self) -> &mut u64 {
        &mut self.created_at_ms
    }
}

impl ExpirableWatchtowerRequest for fiber_types::SignedWatchtowerRequest {
    fn created_at_ms_mut(&mut self) -> &mut u64 {
        &mut self.created_at_ms
    }
}

fn expire_requests<T: ExpirableWatchtowerRequest>(
    requests: &mut std::collections::BTreeMap<Hash256, T>,
    now_ms: u64,
) -> Vec<Hash256> {
    let mut expired = Vec::new();
    requests.retain(|id, entry| {
        let created_at_slot = entry.created_at_ms_mut();
        if *created_at_slot == 0 {
            *created_at_slot = now_ms;
        }
        let created_at_ms = *created_at_slot;
        if now_ms >= created_at_ms.saturating_add(crate::ckb::held_cells::WATCHTOWER_HOLD_MS) {
            expired.push(*id);
            false
        } else {
            true
        }
    });
    expired
}

fn finish_watchtower_signing_update<S: WatchtowerStore>(
    store: &S,
    node_id: &NodeId,
    channel_id: Hash256,
    signing_update: crate::signing::SigningUpdate<'_>,
    updated_state: Option<fiber_types::WatchtowerSignerState>,
) {
    finish_watchtower_signing_update_with_backoff_change(
        store,
        node_id,
        channel_id,
        signing_update,
        updated_state,
        None,
    );
}

fn finish_watchtower_signing_update_with_backoff_change<S: WatchtowerStore>(
    store: &S,
    node_id: &NodeId,
    channel_id: Hash256,
    mut signing_update: crate::signing::SigningUpdate<'_>,
    updated_state: Option<fiber_types::WatchtowerSignerState>,
    backoff_transition: Option<(u64, u64)>,
) {
    if let Some(state) = updated_state {
        if signing_update.is_observed() {
            let (_, _, node_retry_after_ms) = store.watchtower_external_signing_stats(node_id);
            signing_update.watchtower_state_with_backoff(channel_id, &state, node_retry_after_ms);
            if let Some((retry_before, retry_after)) = backoff_transition {
                let tenant_backoff_changed = (retry_after > retry_before
                    && retry_after == node_retry_after_ms)
                    || (retry_after < retry_before && retry_before > node_retry_after_ms);
                if tenant_backoff_changed {
                    let threshold = retry_before.max(node_retry_after_ms);
                    for sibling in store.get_watch_channels_for_node(node_id) {
                        if sibling.channel_id == channel_id {
                            continue;
                        }
                        let sibling_state =
                            store.get_watchtower_signer(node_id, &sibling.channel_id);
                        if let fiber_types::WatchtowerSignerState::External(ref ext) = sibling_state
                        {
                            if ext.pending_requests.is_empty() && ext.retry_after_ms < threshold {
                                signing_update.watchtower_state_with_backoff(
                                    sibling.channel_id,
                                    &sibling_state,
                                    node_retry_after_ms,
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    signing_update.publish();
}

pub(crate) fn clear_channel_external_retry_backoff<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
) {
    let signing_scope = events.watchtower(node_id);
    let signing_update = signing_scope.prepare_update();
    let (updated_state, backoff_transition) = store
        .update_watchtower_signer(node_id, channel_id, |state| {
            let mut backoff_transition = None;
            let changed = if let fiber_types::WatchtowerSignerState::External(ext) = state {
                let retry_before = ext.retry_after_ms;
                let had_backoff = ext.consecutive_expired_requests != 0 || retry_before != 0;
                ext.consecutive_expired_requests = 0;
                ext.retry_after_ms = 0;
                if retry_before != 0 {
                    backoff_transition = Some((retry_before, 0));
                }
                had_backoff
            } else {
                false
            };
            Ok::<_, std::convert::Infallible>((changed.then(|| state.clone()), backoff_transition))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update_with_backoff_change(
        store,
        node_id,
        *channel_id,
        signing_update,
        updated_state,
        backoff_transition,
    );
}

fn request_spends_outpoint(
    content: &fiber_types::OnchainSigningContent,
    outpoint: &OutPoint,
) -> bool {
    content
        .transaction
        .raw()
        .inputs()
        .get(0)
        .is_some_and(|input| input.previous_output() == *outpoint)
}

/// Retires obsolete `pending_requests` and `signed_signatures` on the revocation path (both
/// entries referencing the revoked commitment outpoint and entries whose TTL window has elapsed)
/// so channel/tenant/global quotas are released without arming tenant backoff. Preserves
/// `last_applied` if a retired signed transaction is already `Status::Committed`.
pub(crate) fn retire_external_signing_requests_on_revocation<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    client: &CkbRpcClient,
    store: &S,
    node: &NodeId,
    channel_id: &Hash256,
    revoked_commitment_outpoint: &OutPoint,
    now_ms: u64,
) {
    retire_external_signing_requests_on_revocation_with_lookup(
        events,
        store,
        node,
        channel_id,
        revoked_commitment_outpoint,
        now_ms,
        |tx_hash| {
            client
                .get_transaction(tx_hash.clone())
                .map(|opt| opt.map(|resp| resp.tx_status.status))
                .map_err(|_| ())
        },
    );
}

pub(crate) fn retire_external_signing_requests_on_revocation_with_lookup<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node: &NodeId,
    channel_id: &Hash256,
    revoked_commitment_outpoint: &OutPoint,
    now_ms: u64,
    mut get_tx_status: impl FnMut(&ckb_types::H256) -> Result<Option<Status>, ()>,
) {
    let fiber_types::WatchtowerSignerState::External(snapshot) =
        store.get_watchtower_signer(node, channel_id)
    else {
        return;
    };
    if snapshot.is_empty() {
        return;
    }

    // Check confirmation status outside the signer-state write lock for any signed request
    // about to be retired so a committed receipt is never dropped.
    let mut committed_signed_ids = HashSet::new();
    for (id, signed) in &snapshot.signed_signatures {
        let should_retire = request_spends_outpoint(&signed.content, revoked_commitment_outpoint)
            || (signed.created_at_ms > 0
                && now_ms
                    >= signed
                        .created_at_ms
                        .saturating_add(crate::ckb::held_cells::WATCHTOWER_HOLD_MS));
        if should_retire {
            let signed_tx_hash: ckb_types::H256 =
                signed.content.transaction.calc_tx_hash().unpack();
            if matches!(get_tx_status(&signed_tx_hash), Ok(Some(Status::Committed))) {
                committed_signed_ids.insert(*id);
            }
        }
    }

    let scope = events.watchtower(node);
    let notification = scope.prepare_update();
    let updated_state = store
        .update_watchtower_signer(node, channel_id, |state| {
            let mut changed = false;
            if let fiber_types::WatchtowerSignerState::External(ext) = state {
                let pending_before = ext.pending_requests.len();
                ext.pending_requests.retain(|_, entry| {
                    if request_spends_outpoint(&entry.content, revoked_commitment_outpoint) {
                        return false;
                    }
                    if entry.created_at_ms == 0 {
                        entry.created_at_ms = now_ms;
                    }
                    now_ms
                        < entry
                            .created_at_ms
                            .saturating_add(crate::ckb::held_cells::WATCHTOWER_HOLD_MS)
                });
                let mut retired_signed = Vec::new();
                ext.signed_signatures.retain(|id, entry| {
                    let drop_entry =
                        if request_spends_outpoint(&entry.content, revoked_commitment_outpoint) {
                            true
                        } else {
                            if entry.created_at_ms == 0 {
                                entry.created_at_ms = now_ms;
                            }
                            now_ms
                                >= entry
                                    .created_at_ms
                                    .saturating_add(crate::ckb::held_cells::WATCHTOWER_HOLD_MS)
                        };
                    if drop_entry {
                        retired_signed.push(*id);
                        false
                    } else {
                        true
                    }
                });
                if !retired_signed.is_empty()
                    && ext.last_applied.as_ref().is_some_and(|a| {
                        retired_signed.contains(&a.request_id)
                            && !committed_signed_ids.contains(&a.request_id)
                    })
                {
                    ext.last_applied = None;
                }
                if ext.pending_requests.len() != pending_before || !retired_signed.is_empty() {
                    changed = true;
                }
            }
            Ok::<_, std::convert::Infallible>(changed.then(|| state.clone()))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update(store, node, *channel_id, notification, updated_state);
}

/// Expires only unsigned `pending_requests` whose TTL window (`WATCHTOWER_HOLD_MS`) has
/// elapsed, without touching `signed_signatures` or arming tenant retry backoff.
///
/// Used when chain/indexer lookups fail so expired unsigned requests do not stay visible in
/// status or occupy signing quota across repeated RPC errors, while `signed_signatures` are
/// preserved until chain state can be reconciled.
pub(crate) fn expire_channel_pending_external_signing_requests<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node: &NodeId,
    channel_id: &Hash256,
    now_ms: u64,
) {
    let fiber_types::WatchtowerSignerState::External(snapshot) =
        store.get_watchtower_signer(node, channel_id)
    else {
        return;
    };
    let has_expirable_or_unstamped_pending = snapshot.pending_requests.values().any(|entry| {
        entry.created_at_ms == 0
            || now_ms
                >= entry
                    .created_at_ms
                    .saturating_add(crate::ckb::held_cells::WATCHTOWER_HOLD_MS)
    });
    if !has_expirable_or_unstamped_pending {
        return;
    }
    let scope = events.watchtower(node);
    let notification = scope.prepare_update();
    let updated_state = store
        .update_watchtower_signer(node, channel_id, |state| {
            let mut changed = false;
            if let fiber_types::WatchtowerSignerState::External(ext) = state {
                let expired_pending = expire_requests(&mut ext.pending_requests, now_ms);
                if !expired_pending.is_empty() {
                    changed = true;
                }
            }
            Ok::<_, std::convert::Infallible>(changed.then(|| state.clone()))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update(store, node, *channel_id, notification, updated_state);
}

/// Expires pending or unbroadcast signed external signing requests whose TTL window
/// (`WATCHTOWER_HOLD_MS`) has elapsed and arms per-channel/per-node retry backoff.
pub(crate) fn expire_channel_external_signing_requests<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node: &NodeId,
    channel_id: &Hash256,
    now_ms: u64,
) {
    if !matches!(
        store.get_watchtower_signer(node, channel_id),
        fiber_types::WatchtowerSignerState::External(_)
    ) {
        return;
    }
    let scope = events.watchtower(node);
    let notification = scope.prepare_update();
    let (updated_state, backoff_transition) = store
        .update_watchtower_signer(node, channel_id, |state| {
            let mut changed = false;
            let mut backoff_transition = None;
            if let fiber_types::WatchtowerSignerState::External(ext) = state {
                let expired_pending = expire_requests(&mut ext.pending_requests, now_ms);
                let expired_signed = expire_requests(&mut ext.signed_signatures, now_ms);
                if !expired_signed.is_empty()
                    && ext
                        .last_applied
                        .as_ref()
                        .is_some_and(|a| expired_signed.contains(&a.request_id))
                {
                    ext.last_applied = None;
                }
                if !expired_pending.is_empty() || !expired_signed.is_empty() {
                    // Advance backoff at most once per maintenance tick so multiple
                    // concurrent expirations in the same tick do not jump straight to max.
                    let retry_before = ext.retry_after_ms;
                    arm_external_retry_backoff(ext, now_ms);
                    if ext.retry_after_ms != retry_before {
                        backoff_transition = Some((retry_before, ext.retry_after_ms));
                    }
                    changed = true;
                }
            }
            Ok::<_, std::convert::Infallible>((changed.then(|| state.clone()), backoff_transition))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update_with_backoff_change(
        store,
        node,
        *channel_id,
        notification,
        updated_state,
        backoff_transition,
    );
}

/// Holds the cells `tx` spends (`held_cells`), and locks them in `cell_collector` for the rest of
/// this round.
fn hold_sent(tx: &TransactionView, cell_collector: &mut dyn CellCollector) {
    let cells: Vec<OutPoint> = tx.input_pts_iter().collect();
    crate::ckb::held_cells::hold_for_watchtower(
        cells.iter().cloned(),
        crate::now_timestamp_as_millis_u64(),
    );
    for cell in cells {
        if let Err(err) = cell_collector.lock_cell(cell, u64::MAX) {
            error!("Failed to lock a sent cell: {:?}", err);
        }
    }
}

/// Releases watchtower-held cells from `held_cells` and resets `cell_collector`,
/// re-locking any cells that remain genuinely held by funding or other sent watchtower txs.
fn release_watchtower_cells(
    cells: impl IntoIterator<Item = OutPoint>,
    cell_collector: &mut dyn CellCollector,
) {
    crate::ckb::held_cells::release_for_watchtower(cells);
    cell_collector.reset();
    if let Err(err) =
        crate::ckb::held_cells::lock_held(cell_collector, crate::now_timestamp_as_millis_u64())
    {
        error!("Failed to re-lock held cells: {:?}", err);
    }
}

/// Tracks pure-CKB fee cells picked from `cell_collector` during a single watchtower
/// transaction build and releases any cells not kept by a finalized transaction on drop.
struct WatchtowerFeeCellGuard<'a> {
    collector: &'a mut dyn CellCollector,
    picked: Vec<OutPoint>,
    kept: Vec<OutPoint>,
}

impl<'a> WatchtowerFeeCellGuard<'a> {
    fn new(collector: &'a mut dyn CellCollector) -> Self {
        Self {
            collector,
            picked: Vec::new(),
            kept: Vec::new(),
        }
    }

    fn collect_live_cells(
        &mut self,
        query: &CellQueryOptions,
    ) -> Result<(Vec<ckb_sdk::traits::LiveCell>, u64), ckb_sdk::traits::CellCollectorError> {
        let (cells, total_capacity) = self.collector.collect_live_cells(query, true)?;
        self.picked
            .extend(cells.iter().map(|cell| cell.out_point.clone()));
        Ok((cells, total_capacity))
    }

    /// Retain cells that ended up as inputs in the built transaction so `Drop` releases
    /// only any remaining picked-but-unused cells.
    fn keep_tx_inputs(&mut self, tx: &TransactionView) {
        let used: HashSet<OutPoint> = tx.input_pts_iter().collect();
        let mut unused = Vec::new();
        for out_point in std::mem::take(&mut self.picked) {
            if used.contains(&out_point) {
                self.kept.push(out_point);
            } else {
                unused.push(out_point);
            }
        }
        self.picked = unused;
    }
}

impl Drop for WatchtowerFeeCellGuard<'_> {
    fn drop(&mut self) {
        if !self.picked.is_empty() {
            release_watchtower_cells(std::mem::take(&mut self.picked), self.collector);
            for out_point in &self.kept {
                if let Err(err) = self.collector.lock_cell(out_point.clone(), u64::MAX) {
                    error!("Failed to re-lock kept watchtower cell: {:?}", err);
                }
            }
        }
    }
}

fn send_checked_transaction(
    ckb_client: &CkbRpcClient,
    checked_tx: &CheckedTx,
) -> Result<ckb_types::H256, RpcError> {
    ckb_client.send_transaction(checked_tx.as_tx().data().into(), None)
}

#[allow(clippy::too_many_arguments)]
fn build_revocation_tx(
    commitment_tx_out_point: OutPoint,
    commitment_cell_capacity: u64,
    revocation_data: RevocationData,
    x_only_aggregated_pubkey: [u8; 32],
    signer: &LocalSigner,
    cell_collector: &mut impl CellCollector,
    fee_rate: u64,
    rbf: Option<&RevocationRbfContext>,
) -> Result<CheckedTx, Box<dyn std::error::Error>> {
    let revocation_output_capacity: u64 = revocation_data.output.capacity().unpack();
    if revocation_output_capacity > commitment_cell_capacity {
        return Err(anyhow!(
            "revocation output capacity {} exceeds commitment cell capacity {}",
            revocation_output_capacity,
            commitment_cell_capacity
        )
        .into());
    }
    let witness = [
        XUDT_COMPATIBLE_WITNESS.to_vec(),
        vec![0x00], // unlock_count = 0x00 for revocation
        revocation_data.commitment_number.to_be_bytes().to_vec(),
        x_only_aggregated_pubkey.to_vec(),
        revocation_data.aggregated_signature.serialize().to_vec(),
    ]
    .concat();

    let args = signer.pubkey_hash();
    let fee_provider_lock_script = get_script_by_contract(Contract::Secp256k1Lock, args);

    let change_output = CellOutput::new_builder()
        .lock(fee_provider_lock_script.clone())
        .build();
    let change_output_occupied_capacity = change_output
        .occupied_capacity(Capacity::shannons(0))
        .expect("capacity does not overflow")
        .as_u64();
    let placeholder_witness = WitnessArgs::new_builder()
        .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
        .build();

    let mut tx_builder = Transaction::default()
        .as_advanced_builder()
        .cell_deps(get_cell_deps_sync(
            vec![Contract::CommitmentLock, Contract::Secp256k1Lock],
            &revocation_data.output.type_().to_opt(),
        )?)
        .input(
            CellInput::new_builder()
                .previous_output(commitment_tx_out_point)
                .build(),
        )
        .output(revocation_data.output.clone())
        .output_data(revocation_data.output_data)
        .witness(witness.pack())
        .output(change_output.clone())
        .output_data(Bytes::default())
        .witness(placeholder_witness.as_bytes().pack());

    // use two inputs as the maximum fee provider cell inputs
    let fee = compute_revocation_fee(fee_rate, tx_size_with_extra_inputs(&tx_builder, 2)?, rbf)?;
    let min_total_capacity = checked_add_u64(
        change_output_occupied_capacity,
        fee,
        "revocation min capacity",
    )?;
    let mut query = CellQueryOptions::new_lock(fee_provider_lock_script);
    query.script_search_mode = Some(SearchMode::Exact);
    query.secondary_script_len_range = Some(ValueRangeOption::new_exact(0));
    query.data_len_range = Some(ValueRangeOption::new_exact(0));
    query.min_total_capacity = min_total_capacity;
    let mut fee_cells = WatchtowerFeeCellGuard::new(cell_collector);
    let (cells, _total_capacity) = fee_cells.collect_live_cells(&query)?;
    let mut inputs_capacity = 0u64;
    for cell in cells {
        let input_capacity: u64 = cell.output.capacity().unpack();
        inputs_capacity = checked_add_u64(
            inputs_capacity,
            input_capacity,
            "revocation inputs capacity",
        )?;
        tx_builder = tx_builder.input(
            CellInput::new_builder()
                .previous_output(cell.out_point)
                .build(),
        );
        let tx_size = u64::try_from(tx_builder.clone().build().data().serialized_size_in_block())
            .map_err(|_| {
            ArithmeticError::new("transaction size does not fit into u64".to_string())
        })?;
        let fee = compute_revocation_fee(fee_rate, tx_size, rbf)?;
        let required_capacity = checked_add_u64(
            change_output_occupied_capacity,
            fee,
            "revocation required capacity",
        )?;
        if inputs_capacity >= required_capacity {
            let new_change_output = change_output
                .as_builder()
                .capacity(checked_sub_u64(
                    inputs_capacity,
                    fee,
                    "revocation change capacity",
                )?)
                .build();
            let tx = tx_builder
                .set_outputs(vec![revocation_data.output, new_change_output])
                .build();

            let tx = sign_tx(tx, signer)?;
            let checked_tx = CheckedTx::verify_revocation(tx)?;
            fee_cells.keep_tx_inputs(checked_tx.as_tx());
            return Ok(checked_tx);
        }
    }

    Err(Box::new(RpcError::Other(anyhow!("Not enough capacity"))))
}

#[allow(clippy::too_many_arguments)]
fn try_settle_commitment_tx<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    first_commitment_cell: (CellOutput, Bytes),
    first_commitment_tx_out_point: OutPoint,
    ckb_client: &CkbRpcClient,
    channel_data: ChannelData,
    for_remote: bool,
    signer: &LocalSigner,
    cell_collector: &mut impl CellCollector,
    store: &S,
    self_node_id: NodeId,
    first_commitment_block_number: u64,
    cancellation: &CancellationToken,
    fee_rate: u64,
    sweeper: Option<&ActorRef<SweeperMessage>>,
    sweeper_store: Option<&(dyn SweeperStore + Send + Sync)>,
) {
    let commitment_lock = first_commitment_cell.0.lock();
    // Keep the snapshot verified against the original commitment lock throughout
    // settlement. Successor cells have different witness hashes after each unlock.
    let superseded =
        store.get_superseded_remote_settlements(&self_node_id, &channel_data.channel_id);
    let Some((direction, _, settlement_data)) = verify_and_select_settlement_data_with_superseded(
        &channel_data,
        &superseded,
        &commitment_lock,
    ) else {
        error!(
            "Cannot recover settlement snapshot for channel {:?}",
            channel_data.channel_id
        );
        return;
    };
    if direction != for_remote {
        warn!(
            "Settlement direction mismatch for channel {:?}",
            channel_data.channel_id
        );
        return;
    }
    let lock_args = commitment_lock.args().raw_data();
    let initial_tlcs =
        tracked_settlement_tlcs(settlement_data, for_remote, channel_data.channel_features);
    let script = commitment_lock
        .as_builder()
        .args(lock_args[0..36].to_vec().pack())
        .build();
    let tip = ckb_client.get_tip_header();
    if cancellation.is_cancelled() {
        return;
    }
    let (current_epoch, current_time, tip_block_number) = match tip {
        Ok(tip_header) => {
            let tip_block_number = tip_header.inner.number.value();
            let median_time = ckb_client.get_block_median_time(tip_header.hash.clone());
            if cancellation.is_cancelled() {
                return;
            }
            match median_time {
                Ok(Some(median_time)) => {
                    let tip_header: HeaderView = tip_header.into();
                    let epoch = tip_header.epoch();
                    (epoch, median_time.value(), tip_block_number)
                }
                Ok(None) => {
                    error!(
                        "Cannot find median time: {:?}, ckb rpc bug?",
                        tip_header.hash
                    );
                    expire_channel_pending_external_signing_requests(
                        events,
                        store,
                        &self_node_id,
                        &channel_data.channel_id,
                        crate::now_timestamp_as_millis_u64(),
                    );
                    return;
                }
                Err(err) => {
                    error!("Failed to get median time: {:?}", err);
                    expire_channel_pending_external_signing_requests(
                        events,
                        store,
                        &self_node_id,
                        &channel_data.channel_id,
                        crate::now_timestamp_as_millis_u64(),
                    );
                    return;
                }
            }
        }
        Err(err) => {
            error!("Failed to get tip header: {:?}", err);
            expire_channel_pending_external_signing_requests(
                events,
                store,
                &self_node_id,
                &channel_data.channel_id,
                crate::now_timestamp_as_millis_u64(),
            );
            return;
        }
    };

    let search_key = SearchKey {
        script: script.clone().into(),
        script_type: ScriptType::Lock,
        script_search_mode: Some(SearchMode::Prefix),
        with_data: None,
        filter: Some(SearchKeyFilter {
            block_range: Some([
                first_commitment_block_number.into(),
                tip_block_number.saturating_add(1).into(),
            ]),
            ..Default::default()
        }),
        group_by_transaction: Some(true),
    };

    let Some(settlement_scan) = scan_watched_settlement_txs(
        search_key.clone(),
        ckb_client,
        first_commitment_tx_out_point.clone(),
        first_commitment_cell,
        initial_tlcs,
        &channel_data.channel_id,
        store,
        &self_node_id,
        cancellation,
    ) else {
        return;
    };
    if cancellation.is_cancelled() {
        return;
    }
    // Reconcile confirmed settlements FIRST so an offline restart past the TTL preserves
    // `last_applied` (and avoids arming backoff) for already-confirmed settlements, then
    // evict dead fee inputs and expire any genuinely unconfirmed stale requests before building
    // new settlement templates.
    reconcile_and_expire_external_signing_requests(
        events,
        ckb_client,
        store,
        &self_node_id,
        &channel_data.channel_id,
        &settlement_scan.spent_inputs,
        crate::now_timestamp_as_millis_u64(),
    );

    // the live cells number should be 1 or 0 for normal case.
    // however, an attacker may create a lot of cells to implement a tx pinning attack, we have to use loop to get all cells
    let mut after = None;
    loop {
        if cancellation.is_cancelled() {
            return;
        }
        match ckb_client.get_cells(
            search_key.clone(),
            Order::Desc,
            100u32.into(),
            after.clone(),
        ) {
            Ok(cells) => {
                if cells.objects.is_empty() {
                    break;
                }
                after = Some(cells.last_cursor.clone());
                for cell in cells.objects {
                    if cancellation.is_cancelled() {
                        return;
                    }
                    let commitment_tx_hash = cell.out_point.tx_hash.clone();
                    let commitment_tx_out_point =
                        OutPoint::new(commitment_tx_hash.pack(), cell.out_point.index.value());
                    let Some(tracked_tlcs) = settlement_scan
                        .tracked_tlcs_by_outpoint
                        .get(&commitment_tx_out_point)
                    else {
                        warn!(
                            "Found a live settlement cell without a verified TLC identity mapping: {:?}",
                            commitment_tx_out_point
                        );
                        continue;
                    };
                    // is it the first commitment tx which has unlocked funding output or not
                    let is_first = commitment_tx_out_point == first_commitment_tx_out_point;
                    let cell_header: HeaderView =
                        match ckb_client.get_header_by_number(cell.block_number) {
                            Ok(Some(header)) => header.into(),
                            Ok(None) => {
                                error!("Cannot find header: {}", cell.block_number);
                                continue;
                            }
                            Err(err) => {
                                error!("Failed to get header: {:?}", err);
                                continue;
                            }
                        };
                    let cell_header_epoch = cell_header.epoch();

                    let settlement_witness = if is_first {
                        None
                    } else {
                        match ckb_client.get_transaction(commitment_tx_hash.clone()) {
                            Ok(Some(tx_with_status)) => {
                                if tx_with_status.tx_status.status != Status::Committed {
                                    error!("Cannot find the commitment tx: {:?}, status is {:?}, maybe ckb indexer bug?", tx_with_status.tx_status.status, commitment_tx_hash);
                                    continue;
                                } else if let Some(tx) = tx_with_status.transaction {
                                    match tx.inner {
                                        Either::Left(tx) => {
                                            let tx: Transaction = tx.inner.into();
                                            let Some(witness_index) = settlement_scan
                                                .witness_input_indices
                                                .get(&commitment_tx_hash.pack())
                                                .copied()
                                            else {
                                                warn!("Found a commitment tx, but it does not spend a watched commitment outpoint: {:?}", commitment_tx_hash);
                                                continue;
                                            };
                                            match tx.witnesses().get(witness_index) {
                                                Some(witness) => {
                                                    let witness = witness.raw_data();
                                                    if witness.len() > 18
                                                        && witness[0..16] == XUDT_COMPATIBLE_WITNESS
                                                    {
                                                        SettlementWitness::build_from_witness(
                                                            &witness[16..],
                                                        )
                                                    } else {
                                                        warn!("Found a commitment tx, but the witness is invalid: {:?}", commitment_tx_hash);
                                                        continue;
                                                    }
                                                }
                                                None => {
                                                    warn!("Found a commitment tx, but the witnesses are empty: {:?}", commitment_tx_hash);
                                                    continue;
                                                }
                                            }
                                        }
                                        Either::Right(_) => {
                                            // unreachable, ignore
                                            continue;
                                        }
                                    }
                                } else {
                                    error!("Cannot find the commitment tx: {:?}, transaction is none, maybe ckb indexer bug?", commitment_tx_hash);
                                    continue;
                                }
                            }
                            Ok(None) => {
                                error!(
                                    "Cannot find the commitment tx: {:?}, maybe ckb indexer bug?",
                                    commitment_tx_hash
                                );
                                continue;
                            }
                            Err(err) => {
                                error!("Failed to get commitment tx: {:?}", err);
                                continue;
                            }
                        }
                    };
                    if cancellation.is_cancelled() {
                        return;
                    }
                    let commitment_outpoint: OutPoint = cell.out_point.clone().into();
                    let is_local_signer = channel_data.local_settlement_key.is_some();
                    if is_local_signer
                        && has_active_in_flight_watchtower_tx(
                            sweeper_store,
                            ckb_client,
                            &commitment_outpoint,
                            false,
                        )
                    {
                        tracing::debug!(
                            channel_id = %channel_data.channel_id,
                            "Settlement tx already in mempool for commitment cell; delegating fee bumping to sweeper"
                        );
                        continue;
                    }
                    match build_settlement_tx_with_fee_rate(
                        events,
                        cell,
                        cell_header_epoch,
                        current_epoch,
                        current_time,
                        &self_node_id,
                        for_remote,
                        channel_data.clone(),
                        settlement_data,
                        settlement_witness,
                        tracked_tlcs,
                        signer,
                        cell_collector,
                        store,
                        fee_rate,
                    ) {
                        Ok(Some(checked_tx)) => {
                            let tx = checked_tx.as_tx();
                            match send_checked_transaction(ckb_client, &checked_tx) {
                                Ok(tx_hash) => {
                                    info!("Settlement tx: {:?} sent, tx_hash: {:#x}", tx, tx_hash);
                                    if is_local_signer {
                                        hold_sent(tx, cell_collector);
                                        if let Some(sweeper) = sweeper {
                                            let _ = sweeper.send_message(
                                                SweeperMessage::RegisterParentTx {
                                                    tx: tx.clone(),
                                                    parent_fee: None,
                                                    tracked_input: Some(commitment_outpoint),
                                                    is_revocation: false,
                                                },
                                            );
                                        }
                                    } else {
                                        clear_channel_external_retry_backoff(
                                            events,
                                            store,
                                            &self_node_id,
                                            &channel_data.channel_id,
                                        );
                                    }
                                }
                                Err(err) => {
                                    // Never touch operator held_cells for externally funded inputs.
                                    if is_local_signer {
                                        if handle_local_send_tx_error(
                                            tx,
                                            &err,
                                            cell_collector,
                                            ckb_client,
                                            sweeper,
                                            commitment_outpoint,
                                            false,
                                        ) == LocalSendTxErrorAction::ReleaseHold
                                        {
                                            error!(
                                                "Failed to send settlement tx: {:?}, error: {:?}",
                                                tx, err
                                            );
                                        }
                                    } else {
                                        let now_ms = crate::now_timestamp_as_millis_u64();
                                        handle_external_settlement_send_error(
                                            events,
                                            store,
                                            &self_node_id,
                                            &channel_data.channel_id,
                                            tx,
                                            &err,
                                            now_ms,
                                            |outpoint| {
                                                ckb_client
                                                    .get_live_cell(outpoint.clone().into(), false)
                                                    .map(|cell| cell.status)
                                                    .map_err(|_| ())
                                            },
                                            |tx_hash| {
                                                ckb_client
                                                    .get_transaction(tx_hash.clone())
                                                    .map(|opt| {
                                                        opt.map(|resp| resp.tx_status.status)
                                                    })
                                                    .map_err(|_| ())
                                            },
                                        );
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            // ignore, the tx is not ready to settle
                        }
                        Err(err) => {
                            error!("Failed to build settlement tx: {:?}", err);
                        }
                    }
                }
            }
            Err(err) => {
                error!("Failed to get cells: {:?}, aborting settlement scan", err);
                break;
            }
        }
    }
}

impl TrackedSettlementTlc {
    fn from_settlement_tlc(tlc: &SettlementTlc, for_remote: bool) -> Self {
        Self {
            channel_features: ChannelFeatures::V2,
            tlc_id: if for_remote {
                tlc.tlc_id
            } else {
                tlc.tlc_id.flip()
            },
            payment_hash: tlc.payment_hash,
            hash_algorithm: tlc.hash_algorithm,
            witness: settlement_tlc_to_witness(tlc, for_remote),
        }
    }

    fn signing_key(
        &self,
        settlement_data: &SettlementData,
        channel_data: &ChannelData,
        for_remote: bool,
        commitment_number: u64,
    ) -> Result<(fiber_types::OnchainKeyPurpose, Option<Privkey>), Box<dyn std::error::Error>> {
        // Witness indices shift after unlocks, so resolve the verified identity
        // before reading the key's original derivation index from the snapshot.
        let tlc = settlement_data
            .tlcs
            .iter()
            .find(|tlc| Self::from_settlement_tlc(tlc, for_remote) == *self)
            .ok_or_else(|| {
                anyhow!("settlement unlock TLC is missing from the selected snapshot")
            })?;
        let derivation_index = match tlc.local_key_commitment_number {
            Some(index) => index,
            // Legacy local keys sign directly; their request purpose is never sent
            // to an external signer and does not enter the signature digest.
            None if tlc.local_key.is_some() => commitment_number,
            None => return Err(anyhow!("external TLC signing derivation index is missing").into()),
        };
        let purpose = fiber_types::OnchainKeyPurpose::Tlc {
            commitment_number: derivation_index,
        };
        if tlc.local_key.is_none() {
            let expected = channel_data
                .expected_onchain_pubkey_with_settlements(
                    &purpose,
                    std::slice::from_ref(settlement_data),
                )
                .map_err(std::io::Error::other)?;
            if Some(expected) != tlc.local_key_pubkey {
                return Err(anyhow!(
                    "external TLC signing public key does not match the selected snapshot"
                )
                .into());
            }
        }
        Ok((purpose, tlc.local_key.clone()))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WatchedCommitmentCell {
    output: CellOutput,
    output_data: Bytes,
    tracked_tlcs: Vec<TrackedSettlementTlc>,
}

struct WatchedSettlementScan {
    witness_input_indices: HashMap<ckb_types::packed::Byte32, usize>,
    tracked_tlcs_by_outpoint: HashMap<OutPoint, Vec<TrackedSettlementTlc>>,
    spent_inputs: HashSet<OutPoint>,
}

#[allow(clippy::too_many_arguments)]
fn scan_watched_settlement_txs<S: WatchtowerStore>(
    search_key: SearchKey,
    ckb_client: &CkbRpcClient,
    first_commitment_tx_out_point: OutPoint,
    first_commitment_cell: (CellOutput, Bytes),
    initial_tlcs: Vec<TrackedSettlementTlc>,
    channel_id: &Hash256,
    store: &S,
    self_node_id: &NodeId,
    cancellation: &CancellationToken,
) -> Option<WatchedSettlementScan> {
    let mut watched_outpoints = HashMap::from([(
        first_commitment_tx_out_point,
        WatchedCommitmentCell {
            output: first_commitment_cell.0,
            output_data: first_commitment_cell.1,
            tracked_tlcs: initial_tlcs,
        },
    )]);
    let mut settlement_witness_input_indices = HashMap::new();

    let mut candidates: Vec<Transaction> = Vec::new();
    let mut after = None;
    loop {
        if cancellation.is_cancelled() {
            return None;
        }
        match ckb_client.get_transactions(
            search_key.clone(),
            Order::Asc,
            100u32.into(),
            after.clone(),
        ) {
            Ok(txs) => {
                if txs.objects.is_empty() {
                    break;
                }
                after = Some(txs.last_cursor.clone());
                for indexed_tx in txs.objects {
                    if cancellation.is_cancelled() {
                        return None;
                    }
                    match ckb_client.get_transaction(indexed_tx.tx_hash()) {
                        Ok(Some(tx_with_status)) => {
                            if tx_with_status.tx_status.status != Status::Committed {
                                error!("Cannot find the tx: {:?}, status is {:?}, maybe ckb indexer bug?", tx_with_status.tx_status.status, indexed_tx.tx_hash());
                            } else if let Some(tx) = tx_with_status.transaction {
                                match tx.inner {
                                    Either::Left(tx) => {
                                        let tx: Transaction = tx.inner.into();
                                        candidates.push(tx);
                                    }
                                    Either::Right(_) => {
                                        // unreachable, ignore
                                    }
                                }
                            }
                        }
                        Ok(None) => {
                            error!(
                                "Cannot find the tx: {:?}, maybe ckb indexer bug?",
                                indexed_tx.tx_hash()
                            );
                        }
                        Err(err) => {
                            error!("Failed to get tx: {:?}", err);
                        }
                    }
                }
            }
            Err(err) => {
                error!(
                    "Failed to get transactions: {:?}, aborting settlement scan",
                    err
                );
                break;
            }
        }
    }

    // Candidates have been confirmed committed. Use positive spend evidence,
    // never absence from an incomplete scan, to invalidate signing requests.
    let spent_inputs = candidates
        .iter()
        .flat_map(|tx| {
            tx.raw()
                .inputs()
                .into_iter()
                .map(|input| input.previous_output())
        })
        .collect();
    let mut processed_tx_hashes = HashSet::new();
    loop {
        let mut progress = false;
        for tx in &candidates {
            if cancellation.is_cancelled() {
                return None;
            }
            let tx_hash = tx.calc_tx_hash();
            if processed_tx_hashes.contains(&tx_hash) {
                continue;
            }
            if let Some(witness_index) = process_watched_settlement_tx(
                tx,
                &mut watched_outpoints,
                &mut processed_tx_hashes,
                channel_id,
                store,
                self_node_id,
            ) {
                settlement_witness_input_indices.insert(tx_hash, witness_index);
                progress = true;
            }
        }
        if !progress {
            break;
        }
    }
    Some(WatchedSettlementScan {
        witness_input_indices: settlement_witness_input_indices,
        tracked_tlcs_by_outpoint: watched_outpoints
            .into_iter()
            .map(|(outpoint, cell)| (outpoint, cell.tracked_tlcs))
            .collect(),
        spent_inputs,
    })
}

fn evict_failed_signed_settlement_tx<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    failed_raw: &[u8],
    now_ms: u64,
) {
    let scope = events.watchtower(node_id);
    let notification = scope.prepare_update();
    let (updated_state, backoff_transition) = store
        .update_watchtower_signer(node_id, channel_id, |state| {
            let mut changed = false;
            let mut backoff_transition = None;
            if let fiber_types::WatchtowerSignerState::External(ext) = state {
                let mut evicted_ids = Vec::new();
                ext.signed_signatures.retain(|id, signed| {
                    if signed.content.transaction.raw().as_slice() == failed_raw {
                        evicted_ids.push(*id);
                        false
                    } else {
                        true
                    }
                });
                if !evicted_ids.is_empty() {
                    if ext
                        .last_applied
                        .as_ref()
                        .is_some_and(|a| evicted_ids.contains(&a.request_id))
                    {
                        ext.last_applied = None;
                    }
                    let retry_before = ext.retry_after_ms;
                    arm_external_retry_backoff(ext, now_ms);
                    if ext.retry_after_ms != retry_before {
                        backoff_transition = Some((retry_before, ext.retry_after_ms));
                    }
                    changed = true;
                }
            }
            Ok::<_, std::convert::Infallible>((changed.then(|| state.clone()), backoff_transition))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update_with_backoff_change(
        store,
        node_id,
        *channel_id,
        notification,
        updated_state,
        backoff_transition,
    );
}

fn evict_dead_fee_signing_requests<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    dead: &HashSet<Hash256>,
) {
    if dead.is_empty() {
        return;
    }
    let scope = events.watchtower(node_id);
    let notification = scope.prepare_update();
    let updated_state = store
        .update_watchtower_signer(node_id, channel_id, |state| {
            let mut changed = false;
            if let fiber_types::WatchtowerSignerState::External(external) = state {
                let before = external.pending_requests.len() + external.signed_signatures.len();
                external.pending_requests.retain(|id, _| !dead.contains(id));
                let mut evicted_signed = false;
                external.signed_signatures.retain(|id, _| {
                    if dead.contains(id) {
                        evicted_signed = true;
                        false
                    } else {
                        true
                    }
                });
                if evicted_signed
                    && external
                        .last_applied
                        .as_ref()
                        .is_some_and(|a| dead.contains(&a.request_id))
                {
                    external.last_applied = None;
                }
                changed =
                    before != external.pending_requests.len() + external.signed_signatures.len();
            }
            Ok::<_, std::convert::Infallible>(changed.then(|| state.clone()))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update(store, node_id, *channel_id, notification, updated_state);
}

/// Whether a CKB `send_transaction` JSON-RPC error definitively rejects this signed transaction
/// (as opposed to already-in-mempool, `-301` resolve reconciliation, temporary tip-lag immaturity,
/// or a transient node/pool error such as `PoolIsFull`, `MaxAncestorsCountLimit`, or
/// `InternalError`).
fn is_definitive_send_tx_rpc_rejection(err: &ckb_sdk::RpcError) -> bool {
    let ckb_sdk::RpcError::Rpc(e) = err else {
        return false;
    };
    match e.code.code() {
        -302 => {
            // TransactionFailedToVerify: temporary tip-lag immaturity (relative epoch delay,
            // absolute timestamp since, or coinbase/cellbase maturity not yet satisfied on this
            // CKB node) is retryable.
            let is_immature = |text: &str| text.contains("Immature") || text.contains("Immaturity");
            let retryable_immaturity = is_immature(&e.message)
                || e.data.as_ref().is_some_and(|d| is_immature(&d.to_string()));
            !retryable_immaturity
        }
        -1102 // PoolRejectedTransactionByOutputsValidator
        | -1104 // PoolRejectedTransactionByMinFeeRate
        | -1108 // PoolRejectedMalformedTransaction
        | -1110 // PoolRejectedTransactionByMaxFeeLimit
        | -1111 // PoolRejectedRBF
        | -32602 => true, // InvalidParams
        _ => false,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_external_settlement_send_error<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    tx: &TransactionView,
    err: &ckb_sdk::RpcError,
    now_ms: u64,
    mut get_live_cell: impl FnMut(&OutPoint) -> Result<String, ()>,
    mut get_tx_status: impl FnMut(&ckb_types::H256) -> Result<Option<Status>, ()>,
) {
    match err {
        ckb_sdk::RpcError::Rpc(e) if e.code.code() == -1107 => {
            tracing::debug!("Settlement tx {:#x} already in mempool", tx.hash());
        }
        ckb_sdk::RpcError::Rpc(e) if e.code.code() == -301 => {
            // TransactionFailedToResolve: reconcile before evicting so an already-confirmed
            // settlement preserves `last_applied` (no backoff) and an unsynced funding input
            // (`Unknown`) is retained for retry rather than forcing an offline wallet to re-sign.
            let signed_tx_hash: ckb_types::H256 = tx.hash().unpack();
            let commitment_outpoint = tx.data().raw().inputs().get(0).map(|i| i.previous_output());
            match get_tx_status(&signed_tx_hash) {
                Ok(Some(Status::Committed)) => {
                    if let Some(commitment_outpoint) = commitment_outpoint {
                        prune_spent_signing_requests(
                            events,
                            store,
                            node_id,
                            channel_id,
                            &HashSet::from([commitment_outpoint]),
                        );
                    }
                    tracing::info!(
                        channel_id = %channel_id,
                        tx_hash = %signed_tx_hash,
                        "Settlement tx already committed after -301; pruned signed entry while preserving receipt"
                    );
                    return;
                }
                Ok(Some(Status::Proposed | Status::Pending)) => {
                    tracing::info!(
                        channel_id = %channel_id,
                        tx_hash = %signed_tx_hash,
                        "Settlement tx observed in pool after -301; retaining signed request"
                    );
                    return;
                }
                _ => {}
            }
            let Some(commitment_outpoint) = commitment_outpoint else {
                let failed_raw = tx.data().raw();
                evict_failed_signed_settlement_tx(
                    events,
                    store,
                    node_id,
                    channel_id,
                    failed_raw.as_slice(),
                    now_ms,
                );
                error!(
                    "Failed to send settlement tx (-301): {:?}, error: {:?}",
                    tx, err
                );
                return;
            };
            match classify_outpoint_liveness(
                &commitment_outpoint,
                &mut get_live_cell,
                &mut get_tx_status,
            ) {
                OutpointLiveness::ConfirmedSpent => {
                    prune_spent_signing_requests(
                        events,
                        store,
                        node_id,
                        channel_id,
                        &HashSet::from([commitment_outpoint]),
                    );
                    tracing::info!(
                        channel_id = %channel_id,
                        tx_hash = %signed_tx_hash,
                        "Commitment cell already spent after -301; pruned signed entry while preserving receipt"
                    );
                }
                OutpointLiveness::Unknown => {
                    warn!(
                        channel_id = %channel_id,
                        tx_hash = %signed_tx_hash,
                        error = ?err,
                        "Settlement tx -301 with unknown commitment cell liveness; retaining signed request"
                    );
                }
                OutpointLiveness::Live => {
                    let mut any_fee_input_unknown = false;
                    let mut any_fee_input_confirmed_spent = false;
                    for input in tx.data().raw().inputs().into_iter().skip(1) {
                        match classify_outpoint_liveness(
                            &input.previous_output(),
                            &mut get_live_cell,
                            &mut get_tx_status,
                        ) {
                            OutpointLiveness::Live => {}
                            OutpointLiveness::Unknown => {
                                any_fee_input_unknown = true;
                            }
                            OutpointLiveness::ConfirmedSpent => {
                                any_fee_input_confirmed_spent = true;
                            }
                        }
                    }
                    if any_fee_input_unknown && !any_fee_input_confirmed_spent {
                        warn!(
                            channel_id = %channel_id,
                            tx_hash = %signed_tx_hash,
                            error = ?err,
                            "Settlement tx -301 with unsynced funding input; retaining signed request"
                        );
                        return;
                    }
                    if !any_fee_input_confirmed_spent {
                        let mut any_cell_dep_unknown = false;
                        let mut any_cell_dep_confirmed_spent = false;
                        for dep in tx.data().raw().cell_deps().into_iter() {
                            match classify_outpoint_liveness(
                                &dep.out_point(),
                                &mut get_live_cell,
                                &mut get_tx_status,
                            ) {
                                OutpointLiveness::Live => {}
                                OutpointLiveness::Unknown => {
                                    any_cell_dep_unknown = true;
                                }
                                OutpointLiveness::ConfirmedSpent => {
                                    any_cell_dep_confirmed_spent = true;
                                }
                            }
                        }
                        if any_cell_dep_unknown && !any_cell_dep_confirmed_spent {
                            warn!(
                                channel_id = %channel_id,
                                tx_hash = %signed_tx_hash,
                                error = ?err,
                                "Settlement tx -301 with unsynced cell_dep; retaining signed request"
                            );
                            return;
                        }
                    }
                    // Guard against TOCTOU where a block confirms the settlement (or the tx enters
                    // the pool) between checking `inputs[0]` (Live) and `inputs[1..]` / `cell_deps`.
                    match get_tx_status(&signed_tx_hash) {
                        Ok(Some(Status::Committed)) => {
                            prune_spent_signing_requests(
                                events,
                                store,
                                node_id,
                                channel_id,
                                &HashSet::from([commitment_outpoint]),
                            );
                            tracing::info!(
                                channel_id = %channel_id,
                                tx_hash = %signed_tx_hash,
                                "Settlement tx confirmed during -301 reconciliation; pruned signed entry while preserving receipt"
                            );
                            return;
                        }
                        Ok(Some(Status::Proposed | Status::Pending)) => {
                            tracing::info!(
                                channel_id = %channel_id,
                                tx_hash = %signed_tx_hash,
                                "Settlement tx observed in pool during -301 reconciliation; retaining signed request"
                            );
                            return;
                        }
                        _ => {}
                    }
                    match classify_outpoint_liveness(
                        &commitment_outpoint,
                        &mut get_live_cell,
                        &mut get_tx_status,
                    ) {
                        OutpointLiveness::ConfirmedSpent => {
                            prune_spent_signing_requests(
                                events,
                                store,
                                node_id,
                                channel_id,
                                &HashSet::from([commitment_outpoint]),
                            );
                            tracing::info!(
                                channel_id = %channel_id,
                                tx_hash = %signed_tx_hash,
                                "Commitment cell already spent during -301 reconciliation; pruned signed entry while preserving receipt"
                            );
                        }
                        OutpointLiveness::Unknown => {
                            warn!(
                                channel_id = %channel_id,
                                tx_hash = %signed_tx_hash,
                                error = ?err,
                                "Commitment cell liveness became unknown during -301 reconciliation; retaining signed request"
                            );
                        }
                        OutpointLiveness::Live => {
                            let failed_raw = tx.data().raw();
                            evict_failed_signed_settlement_tx(
                                events,
                                store,
                                node_id,
                                channel_id,
                                failed_raw.as_slice(),
                                now_ms,
                            );
                            error!(
                                "Failed to send settlement tx (-301): {:?}, error: {:?}",
                                tx, err
                            );
                        }
                    }
                }
            }
        }
        _ if is_definitive_send_tx_rpc_rejection(err) => {
            // Definitive CKB RPC rejection: evict the signed request, clear `last_applied`,
            // and arm retry backoff.
            let failed_raw = tx.data().raw();
            evict_failed_signed_settlement_tx(
                events,
                store,
                node_id,
                channel_id,
                failed_raw.as_slice(),
                now_ms,
            );
            error!("Failed to send settlement tx: {:?}, error: {:?}", tx, err);
        }
        _ => {
            // Retryable RPC error (e.g. PoolIsFull / MaxAncestorsCountLimit / Immature /
            // InternalError) or transport/timeout error: retain `signed_signatures` +
            // `last_applied` and retry on the next scan until a definitive rejection,
            // confirmation, or TTL expiry resolves it.
            let tx_hash: ckb_types::H256 = tx.hash().unpack();
            match get_tx_status(&tx_hash) {
                Ok(Some(Status::Committed | Status::Proposed | Status::Pending)) => {
                    tracing::info!(
                        channel_id = %channel_id,
                        tx_hash = %tx_hash,
                        "Settlement tx observed on CKB node after retryable send error; retaining receipt"
                    );
                }
                _ => {
                    warn!(
                        channel_id = %channel_id,
                        tx_hash = %tx_hash,
                        error = ?err,
                        "Settlement tx broadcast deferred after retryable error; retaining signed request"
                    );
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OutpointLiveness {
    Live,
    ConfirmedSpent,
    Unknown,
}

fn classify_outpoint_liveness(
    outpoint: &OutPoint,
    get_live_cell: &mut impl FnMut(&OutPoint) -> Result<String, ()>,
    get_tx_status: &mut impl FnMut(&ckb_types::H256) -> Result<Option<Status>, ()>,
) -> OutpointLiveness {
    match get_live_cell(outpoint) {
        Ok(status) if status == "live" => OutpointLiveness::Live,
        Ok(_) => {
            // CKB `get_live_cell` reports `"unknown"` both for spent cells AND for cells in blocks
            // this node has not synced yet. Only classify the cell as confirmed-spent when its
            // parent transaction is already `Committed` on this node.
            let parent_tx_hash: ckb_types::H256 = outpoint.tx_hash().unpack();
            match get_tx_status(&parent_tx_hash) {
                Ok(Some(Status::Committed)) => OutpointLiveness::ConfirmedSpent,
                _ => OutpointLiveness::Unknown,
            }
        }
        Err(()) => OutpointLiveness::Unknown,
    }
}

fn classify_dead_fee_signing_requests(
    external: &fiber_types::WatchtowerExternalSignerState,
    mut get_live_cell: impl FnMut(&OutPoint) -> Result<String, ()>,
    mut get_tx_status: impl FnMut(&ckb_types::H256) -> Result<Option<Status>, ()>,
) -> (HashSet<OutPoint>, HashSet<Hash256>) {
    let mut confirmed_spent_inputs = HashSet::new();
    let mut dead_fee_only = HashSet::new();
    for (id, content, from_signed) in external
        .pending_requests
        .iter()
        .map(|(id, req)| (*id, &req.content, false))
        .chain(
            external
                .signed_signatures
                .iter()
                .map(|(id, req)| (*id, &req.content, true)),
        )
    {
        let mut inputs = content.transaction.raw().inputs().into_iter();
        let Some(commitment_input) = inputs.next() else {
            continue;
        };
        let commitment_outpoint = commitment_input.previous_output();
        match classify_outpoint_liveness(
            &commitment_outpoint,
            &mut get_live_cell,
            &mut get_tx_status,
        ) {
            OutpointLiveness::ConfirmedSpent => {
                confirmed_spent_inputs.insert(commitment_outpoint);
            }
            OutpointLiveness::Unknown => {
                // If `inputs[0]` was not reported live and its parent lookup was inconclusive,
                // check whether the signed settlement tx itself is already `Committed` before
                // TTL expiry can clear `last_applied`.
                if from_signed {
                    let signed_tx_hash: ckb_types::H256 =
                        content.transaction.calc_tx_hash().unpack();
                    if matches!(get_tx_status(&signed_tx_hash), Ok(Some(Status::Committed))) {
                        confirmed_spent_inputs.insert(commitment_outpoint);
                    }
                }
            }
            OutpointLiveness::Live => {
                let fee_input_confirmed_spent = inputs.any(|input| {
                    classify_outpoint_liveness(
                        &input.previous_output(),
                        &mut get_live_cell,
                        &mut get_tx_status,
                    ) == OutpointLiveness::ConfirmedSpent
                });
                if fee_input_confirmed_spent {
                    // Guard against TOCTOU where a block confirms the settlement between checking
                    // `inputs[0]` (Live) and `inputs[1..]` (ConfirmedSpent).
                    if from_signed {
                        let signed_tx_hash: ckb_types::H256 =
                            content.transaction.calc_tx_hash().unpack();
                        if matches!(get_tx_status(&signed_tx_hash), Ok(Some(Status::Committed))) {
                            confirmed_spent_inputs.insert(commitment_outpoint);
                            continue;
                        }
                    }
                    match classify_outpoint_liveness(
                        &commitment_outpoint,
                        &mut get_live_cell,
                        &mut get_tx_status,
                    ) {
                        OutpointLiveness::Live => {
                            dead_fee_only.insert(id);
                        }
                        OutpointLiveness::ConfirmedSpent => {
                            confirmed_spent_inputs.insert(commitment_outpoint);
                        }
                        OutpointLiveness::Unknown => {}
                    }
                }
            }
        }
    }
    (confirmed_spent_inputs, dead_fee_only)
}

fn prune_dead_fee_signing_requests_with_lookups<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    get_live_cell: impl FnMut(&OutPoint) -> Result<String, ()>,
    get_tx_status: impl FnMut(&ckb_types::H256) -> Result<Option<Status>, ()>,
) {
    let fiber_types::WatchtowerSignerState::External(external) =
        store.get_watchtower_signer(node_id, channel_id)
    else {
        return;
    };
    if external.is_empty() {
        return;
    }
    // Do not perform RPC calls while holding the signer-state write lock.
    // Distinguish requests whose funding input is confirmed-spent while `inputs[0]` is still live
    // (evict + clear `last_applied`) from multi-input settlements that just confirmed on-chain
    // (`inputs[0]` is also confirmed-spent -> preserve `last_applied`) and from funding cells whose
    // parent tx is not yet visible on this node (`Unknown` -> retain without eviction).
    let (confirmed_spent_inputs, dead_fee_only) =
        classify_dead_fee_signing_requests(&external, get_live_cell, get_tx_status);
    prune_spent_signing_requests(events, store, node_id, channel_id, &confirmed_spent_inputs);
    evict_dead_fee_signing_requests(events, store, node_id, channel_id, &dead_fee_only);
}

#[allow(clippy::too_many_arguments)]
fn reconcile_and_expire_external_signing_requests_with_lookups<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    spent_inputs: &HashSet<OutPoint>,
    now_ms: u64,
    get_live_cell: impl FnMut(&OutPoint) -> Result<String, ()>,
    get_tx_status: impl FnMut(&ckb_types::H256) -> Result<Option<Status>, ()>,
) {
    prune_spent_signing_requests(events, store, node_id, channel_id, spent_inputs);
    prune_dead_fee_signing_requests_with_lookups(
        events,
        store,
        node_id,
        channel_id,
        get_live_cell,
        get_tx_status,
    );
    expire_channel_external_signing_requests(events, store, node_id, channel_id, now_ms);
}

#[allow(clippy::too_many_arguments)]
fn reconcile_and_expire_external_signing_requests<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    client: &CkbRpcClient,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    spent_inputs: &HashSet<OutPoint>,
    now_ms: u64,
) {
    reconcile_and_expire_external_signing_requests_with_lookups(
        events,
        store,
        node_id,
        channel_id,
        spent_inputs,
        now_ms,
        |outpoint| {
            client
                .get_live_cell(outpoint.clone().into(), false)
                .map(|cell| cell.status)
                .map_err(|_| ())
        },
        |tx_hash| {
            client
                .get_transaction(tx_hash.clone())
                .map(|opt| opt.map(|resp| resp.tx_status.status))
                .map_err(|_| ())
        },
    );
}

fn prune_spent_signing_requests<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: &Hash256,
    spent_inputs: &HashSet<OutPoint>,
) {
    if spent_inputs.is_empty() {
        return;
    }
    let signing_scope = events.watchtower(node_id);
    let signing_update = signing_scope.prepare_update();
    let updated_state = store
        .update_watchtower_signer(node_id, channel_id, |state| {
            let mut changed = false;
            if let fiber_types::WatchtowerSignerState::External(external) = state {
                let count = external.pending_requests.len() + external.signed_signatures.len();
                let mut fee_only_spent_ids = HashSet::new();
                let mut check_unspent =
                    |id: &Hash256, content: &fiber_types::OnchainSigningContent| {
                        let mut inputs = content.transaction.raw().inputs().into_iter();
                        let commitment_spent = inputs
                            .next()
                            .is_some_and(|input| spent_inputs.contains(&input.previous_output()));
                        if commitment_spent {
                            return false;
                        }
                        let fee_spent =
                            inputs.any(|input| spent_inputs.contains(&input.previous_output()));
                        if fee_spent {
                            fee_only_spent_ids.insert(*id);
                            return false;
                        }
                        true
                    };
                external
                    .pending_requests
                    .retain(|id, req| check_unspent(id, &req.content));
                external
                    .signed_signatures
                    .retain(|id, req| check_unspent(id, &req.content));
                // Preserve `last_applied` as an idempotent receipt when the commitment cell
                // (`inputs[0]`) confirmed on-chain; clear it if only a wallet fee input was
                // spent while `inputs[0]` stayed live.
                if !fee_only_spent_ids.is_empty()
                    && external
                        .last_applied
                        .as_ref()
                        .is_some_and(|a| fee_only_spent_ids.contains(&a.request_id))
                {
                    external.last_applied = None;
                }
                if count != external.pending_requests.len() + external.signed_signatures.len() {
                    changed = true;
                }
            }
            Ok::<_, std::convert::Infallible>(changed.then(|| state.clone()))
        })
        .expect("infallible signer update");
    finish_watchtower_signing_update(store, node_id, *channel_id, signing_update, updated_state);
}

#[allow(clippy::too_many_arguments)]
fn process_watched_settlement_tx<S: WatchtowerStore>(
    tx: &Transaction,
    watched_outpoints: &mut HashMap<OutPoint, WatchedCommitmentCell>,
    processed_tx_hashes: &mut HashSet<ckb_types::packed::Byte32>,
    channel_id: &Hash256,
    store: &S,
    self_node_id: &NodeId,
) -> Option<usize> {
    let tx_hash = tx.calc_tx_hash();
    if processed_tx_hashes.contains(&tx_hash) {
        return None;
    }
    // The commitment-lock contract reads `load_witness(0, Source::GroupInput)`.
    // Since it enforces a single group input, that witness is stored at the
    // global input index that spends the watched commitment/settlement cell,
    // not necessarily at `witnesses[0]`.
    let inputs = tx.raw().inputs();
    let (watched_input_index, watched_outpoint) = (0..inputs.len()).find_map(|index| {
        let previous_output = inputs
            .get(index)
            .expect("input index checked")
            .previous_output();
        watched_outpoints
            .contains_key(&previous_output)
            .then_some((index, previous_output))
    })?;

    let watched_cell = watched_outpoints.get(&watched_outpoint)?.clone();
    // Classify the transition using the exact commitment-lock rules rather than checking
    // only whether `output[0]` has a matching commitment lock prefix. When `two_parties_all_settled`
    // or a CKB cell reaches `new_amount == 0`, any `output[0]` is unconditionally ignored; for a
    // UDT cell reaching `new_amount == 0` with `!two_parties_all_settled`, `output[0]` is tracked
    // only if it satisfies the full successor invariants (carrying the unsettled party's reserved CKB).
    let (settlement_witness, terminal) = match classify_settlement_transition(
        &watched_cell.output,
        watched_cell.output_data.raw_data().as_ref(),
        tx,
        watched_input_index,
    ) {
        SettlementTransition::Terminal { witness } => (witness, true),
        SettlementTransition::Successor { witness } => (witness, false),
        SettlementTransition::Revocation => {
            debug!(
                "Ignoring revocation transaction for channel {:?}, tx {:?}",
                channel_id, tx_hash
            );
            return None;
        }
        SettlementTransition::Invalid(reason) => {
            warn!(
                "Ignoring invalid settlement transition for channel {:?}, tx {:?}: {}",
                channel_id, tx_hash, reason
            );
            return None;
        }
    };

    let remaining_tlcs = reconcile_settlement_witness(
        tx,
        &settlement_witness,
        channel_id,
        store,
        self_node_id,
        &watched_cell.tracked_tlcs,
        terminal,
    )?;
    processed_tx_hashes.insert(tx_hash.clone());
    watched_outpoints.remove(&watched_outpoint);

    if !terminal {
        let output = tx
            .raw()
            .outputs()
            .get(0)
            .expect("verified successor output[0]");
        let output_data = tx.raw().outputs_data().get(0).unwrap_or_default();
        watched_outpoints.insert(
            OutPoint::new(tx_hash, 0),
            WatchedCommitmentCell {
                output,
                output_data,
                tracked_tlcs: remaining_tlcs,
            },
        );
    }

    Some(watched_input_index)
}

/// Validate a settlement witness against the tracked snapshot, persist exact TLC proofs, and
/// return the still-pending TLCs in their next-witness order.
#[allow(clippy::too_many_arguments)]
fn reconcile_settlement_witness<S: WatchtowerStore>(
    tx: &Transaction,
    settlement_witness: &SettlementWitness,
    channel_id: &Hash256,
    store: &S,
    self_node_id: &NodeId,
    tracked_tlcs: &[TrackedSettlementTlc],
    terminal: bool,
) -> Option<Vec<TrackedSettlementTlc>> {
    if settlement_witness.pending_htlcs.len() != tracked_tlcs.len()
        || settlement_witness
            .pending_htlcs
            .iter()
            .zip(tracked_tlcs)
            .any(|(witness_tlc, tracked_tlc)| witness_tlc.to_witness() != tracked_tlc.witness)
    {
        warn!(
            "Settlement witness TLC list does not match the tracked commitment snapshot for channel {:?}, tx {:?}",
            channel_id,
            tx.calc_tx_hash()
        );
        return None;
    }

    let tx_hash: Hash256 = tx.calc_tx_hash().into();
    let mut settled_indices = HashSet::new();
    for unlock in &settlement_witness.unlocks {
        if unlock.unlock_type >= 0xFE {
            debug!(
                "watchtower observed final party unlock 0x{:02x} for channel {:?} with {} pending TLCs tx {:?}",
                unlock.unlock_type,
                channel_id,
                tracked_tlcs.len(),
                tx.calc_tx_hash(),
            );
            continue;
        }

        let index = unlock.unlock_type as usize;
        let Some(tlc) = tracked_tlcs.get(index) else {
            warn!(
                "Settlement witness references invalid TLC index {} for channel {:?}, tx {:?}",
                index,
                channel_id,
                tx.calc_tx_hash()
            );
            return None;
        };
        settled_indices.insert(index);
        let preimage = if unlock.with_preimage {
            Some(unlock.preimage?)
        } else {
            None
        };
        if let Some(preimage) = preimage {
            let discovered_payment_hash: Hash256 = tlc.hash_algorithm.hash(preimage).into();
            if discovered_payment_hash == tlc.payment_hash {
                store.insert_watch_preimage(self_node_id.clone(), tlc.payment_hash, preimage);
            } else {
                error!(
                    "On-chain preimage for channel {:?} tlc {:?} tx {:?} hashes to {:?}, expected full hash {:?}",
                    channel_id,
                    tlc.tlc_id,
                    tx.calc_tx_hash(),
                    discovered_payment_hash,
                    tlc.payment_hash
                );
            }
        }
        store.insert_onchain_tlc_settlement(
            self_node_id,
            channel_id,
            tlc.tlc_id,
            OnChainTlcSettlement {
                payment_hash: tlc.payment_hash,
                hash_algorithm: tlc.hash_algorithm,
                preimage,
                tx_hash,
                tlc_index: unlock.unlock_type,
            },
        );
    }

    if terminal {
        // The unlock consumes the last commitment cell (no valid successor commitment cell exists).
        // Record `preimage: None` only for TLCs that were NOT already explicitly unlocked in this
        // transaction so combined terminal witnesses never drop or overwrite preimage proofs (issue #1611).
        for (index, tlc) in tracked_tlcs.iter().enumerate() {
            if settled_indices.contains(&index) {
                continue;
            }
            store.insert_onchain_tlc_settlement(
                self_node_id,
                channel_id,
                tlc.tlc_id,
                OnChainTlcSettlement {
                    payment_hash: tlc.payment_hash,
                    hash_algorithm: tlc.hash_algorithm,
                    preimage: None,
                    tx_hash,
                    tlc_index: index as u8,
                },
            );
        }
        return Some(Vec::new());
    }

    Some(
        tracked_tlcs
            .iter()
            .enumerate()
            .filter(|(index, _)| !settled_indices.contains(index))
            .map(|(_, tlc)| tlc.clone())
            .collect(),
    )
}

fn verified_watch_preimage<S: WatchtowerStore>(
    store: &S,
    self_node_id: &NodeId,
    tracked_tlc: &TrackedSettlementTlc,
) -> Option<Hash256> {
    let preimage = store.get_watch_preimage(self_node_id, &tracked_tlc.payment_hash)?;
    let discovered_payment_hash: Hash256 = tracked_tlc.hash_algorithm.hash(preimage).into();
    if discovered_payment_hash == tracked_tlc.payment_hash {
        Some(preimage)
    } else {
        warn!(
            "Ignoring watchtower preimage for tlc {:?}: derived hash {:?} using {:?}, expected {:?}",
            tracked_tlc.tlc_id,
            discovered_payment_hash,
            tracked_tlc.hash_algorithm,
            tracked_tlc.payment_hash,
        );
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn build_settlement_tx_with_fee_rate<S: WatchtowerStore>(
    events: &crate::signing::SigningEvents,
    commitment_cell: Cell,
    cell_header_epoch: EpochNumberWithFraction,
    current_epoch: EpochNumberWithFraction,
    current_time: u64,
    self_node_id: &NodeId,
    for_remote: bool,
    channel_data: ChannelData,
    settlement_data: &SettlementData,
    settlement_witness: Option<SettlementWitness>,
    tracked_tlcs: &[TrackedSettlementTlc],
    signer: &LocalSigner,
    cell_collector: &mut dyn CellCollector,
    store: &S,
    fee_rate: u64,
) -> Result<Option<CheckedTx>, Box<dyn std::error::Error>> {
    let cell_output: CellOutput = commitment_cell.output.clone().into();
    let lock_script_args = cell_output.lock().args().raw_data();
    if !valid_v2_commitment_args(&lock_script_args) {
        return Err(anyhow!("invalid V2 commitment lock arguments").into());
    }
    let since = u64::from_le_bytes(lock_script_args[20..28].try_into().expect("u64 from slice"));
    let commitment_number =
        u64::from_be_bytes(lock_script_args[28..36].try_into().expect("u64 from slice"));

    let delay_epoch = {
        let since = Since::from_raw_value(since);
        since
            .is_relative()
            .then(|| {
                since.extract_metric().and_then(|(since_type, value)| {
                    if since_type == SinceType::EpochNumberWithFraction {
                        Some(EpochNumberWithFraction::from_full_value(value))
                    } else {
                        None
                    }
                })
            })
            .flatten()
    };

    if delay_epoch.is_none() {
        return Err(Box::new(RpcError::Other(anyhow!(
            "Found an invalid since commitment cell {:?}",
            commitment_cell
        ))));
    }
    let mut delay_epoch = delay_epoch.unwrap();
    let is_first_settlement = settlement_witness.is_none();
    if settlement_data
        .tlcs
        .iter()
        .any(|tlc| tlc.local_key.is_none() && tlc.local_key_pubkey.is_none())
    {
        return Err(anyhow!("TLC signing public key is missing").into());
    }

    let fee_provider_lock_script =
        get_script_by_contract(Contract::Secp256k1Lock, signer.pubkey_hash());
    let external_signer = channel_data.local_settlement_key.is_none();
    let commitment_outpoint = OutPoint::from(commitment_cell.out_point.clone());
    let existing_external_state = if external_signer {
        match store.get_watchtower_signer(self_node_id, &channel_data.channel_id) {
            fiber_types::WatchtowerSignerState::External(external) => Some(external),
            _ => None,
        }
    } else {
        None
    };
    let commitment_input_data = commitment_cell
        .output_data
        .as_ref()
        .map(|data| data.as_bytes())
        .unwrap_or(&[]);
    let make_settlement_ctx = || SettlementTxInvariantContext {
        for_remote,
        current_time,
        expected_pending_tlc_count: tracked_tlcs.len(),
        input_output: &cell_output,
        input_data: commitment_input_data,
        has_verified_preimage: |i: usize| {
            tracked_tlcs
                .get(i)
                .is_some_and(|tlc| verified_watch_preimage(store, self_node_id, tlc).is_some())
        },
    };
    let verify_finalized = |tx| CheckedTx::verify_settlement(tx, make_settlement_ctx());
    if let Some(external) = existing_external_state.as_ref() {
        // Broadcast any already-accepted signed settlement for this live commitment cell before
        // ranking new claims, so an offline wallet's valid signature is not stranded if a higher-
        // priority claim (e.g. a larger preimage) becomes eligible between submit and broadcast.
        let mut unsafe_ids = HashSet::new();
        for (&pending_id, pending) in &external.pending_requests {
            if !request_spends_outpoint(&pending.content, &commitment_outpoint) {
                continue;
            }
            let pending_tx = pending.content.transaction.clone().into_view();
            if let Err(err) = verify_settlement_template(&pending_tx, &make_settlement_ctx()) {
                if !err.is_transient() {
                    warn!(
                        channel_id = %channel_data.channel_id,
                        request_id = %pending_id,
                        "retiring invalid pending watchtower settlement template: {err}"
                    );
                    unsafe_ids.insert(pending_id);
                }
            }
        }
        for (&signed_id, signed) in &external.signed_signatures {
            if signed
                .content
                .transaction
                .raw()
                .inputs()
                .get(0)
                .is_none_or(|input| input.previous_output() != commitment_outpoint)
                || !channel_data
                    .expected_onchain_pubkey_with_settlements(
                        &signed.content.key_purpose,
                        std::slice::from_ref(settlement_data),
                    )
                    .is_ok_and(|pk| {
                        super::verify_onchain_signature(&pk, &signed.content, &signed.signature)
                            .is_ok()
                    })
            {
                continue;
            }
            let with_preimage = signed
                .content
                .transaction
                .witnesses()
                .get(0)
                .ok_or_else(|| anyhow!("signed watchtower tx missing witness[0]"))
                .and_then(|w| {
                    fiber_types::watchtower::settlement_witness_with_preimage(w.raw_data().as_ref())
                        .map_err(|e| anyhow!(e))
                });
            match with_preimage {
                Ok(with_preimage) => {
                    let signed_tx = signed.content.transaction.clone().into_view();
                    match verify_signed_settlement_tx(
                        signed_tx,
                        signed.signature,
                        with_preimage,
                        &verify_finalized,
                    ) {
                        SignedSettlementCheck::Verified(_) => {}
                        SignedSettlementCheck::Defer(reason) => {
                            warn!(
                                channel_id = %channel_data.channel_id,
                                request_id = %signed_id,
                                "deferring immature signed watchtower settlement tx: {reason}"
                            );
                            continue;
                        }
                        SignedSettlementCheck::Retire(reason) => {
                            warn!(
                                channel_id = %channel_data.channel_id,
                                request_id = %signed_id,
                                "retiring invalid signed watchtower settlement tx: {reason}"
                            );
                            unsafe_ids.insert(signed_id);
                            continue;
                        }
                    }
                    if let Some(checked) = apply_existing_signed_settlement_tx(
                        events,
                        store,
                        self_node_id,
                        channel_data.channel_id,
                        signed_id,
                        &signed.content,
                        with_preimage,
                        verify_finalized,
                    )? {
                        if !unsafe_ids.is_empty() {
                            evict_dead_fee_signing_requests(
                                events,
                                store,
                                self_node_id,
                                &channel_data.channel_id,
                                &unsafe_ids,
                            );
                        }
                        return Ok(Some(checked));
                    }
                }
                Err(err) => {
                    warn!(
                        channel_id = %channel_data.channel_id,
                        request_id = %signed_id,
                        "ignoring malformed signed watchtower witness: {err}"
                    );
                }
            }
        }
        if !unsafe_ids.is_empty() {
            evict_dead_fee_signing_requests(
                events,
                store,
                self_node_id,
                &channel_data.channel_id,
                &unsafe_ids,
            );
        }
    }
    let is_udt_channel = channel_data.funding_udt_type_script.is_some();
    let self_fundable_min =
        fiber_types::watchtower::EXTERNAL_SELF_FUNDABLE_CKB_MIN_CAPACITY as u128;
    // Rank eligible TLC candidates for externally funded channels so a wallet without spare cells
    // can claim a self-fundable CKB preimage payout (>= 61 CKB + fee buffer) ahead of a smaller
    // or timeout TLC that requires an auxiliary wallet input. Never rank party balance settlement
    // (`0xFE`/`0xFF`) ahead of locally claimable TLCs while the counterparty slot is non-zero,
    // because zeroing our balance slot enables `two_parties_all_settled` for the counterparty.
    let tlc_candidate_priority = |with_preimage: bool, amount: u128| -> (bool, u128) {
        let self_fundable = !is_udt_channel && with_preimage && amount >= self_fundable_min;
        (self_fundable, amount)
    };
    let change_output = CellOutput::new_builder()
        .lock(fee_provider_lock_script.clone())
        .build();

    let mut two_parties_all_settled = false;
    let (unlock, mut unlock_amount, unlock_key, new_settlement_witness) = match settlement_witness {
        Some(mut sw) => {
            if sw.update() {
                if sw.pending_htlcs.len() != tracked_tlcs.len()
                    || sw.pending_htlcs.iter().zip(tracked_tlcs).any(
                        |(witness_tlc, tracked_tlc)| {
                            witness_tlc.to_witness() != tracked_tlc.witness
                        },
                    )
                {
                    warn!(
                        "Current settlement witness does not match the verified TLC identity mapping for channel {:?}",
                        channel_data.channel_id
                    );
                    return Ok(None);
                }
                let local_pubkey_hash = channel_data_local_settlement_pubkey_hash(&channel_data);
                debug!("channel_data local_settlement_key pubkey hash: {:?}，sw settlement_remote_pubkey_hash: {:?}, sw settlement_local_pubkey_hash: {:?}, for_remote: {}",
                    local_pubkey_hash, sw.settlement_remote_pubkey_hash, sw.settlement_local_pubkey_hash, for_remote);
                let (our_slot, other_slot, our_balance_amount, balance_unlock_type) = if for_remote
                {
                    (
                        sw.settlement_local_pubkey_hash,
                        sw.settlement_remote_pubkey_hash,
                        sw.settlement_local_amount,
                        0xFFu8,
                    )
                } else {
                    (
                        sw.settlement_remote_pubkey_hash,
                        sw.settlement_local_pubkey_hash,
                        sw.settlement_remote_amount,
                        0xFEu8,
                    )
                };
                let local_balance_unsettled = our_slot == local_pubkey_hash;
                if !local_balance_unsettled && our_slot != [0u8; 20] {
                    return Ok(None);
                }
                two_parties_all_settled = local_balance_unsettled && other_slot == [0u8; 20];
                if two_parties_all_settled {
                    (
                        Unlock {
                            unlock_type: balance_unlock_type,
                            with_preimage: false,
                            signature: [0u8; 65],
                            preimage: None,
                        },
                        our_balance_amount,
                        channel_data.local_settlement_key.clone(),
                        sw.to_witness(),
                    )
                } else {
                    let mut pending_tlcs_count = sw.pending_htlcs.len();
                    let mut unlock_option: Option<(Unlock, u128, Option<Privkey>)> = None;
                    let mut best_priority: Option<(bool, u128)> = None;
                    for (i, tlc) in sw.pending_htlcs.iter().enumerate() {
                        let expiry = match tlc.absolute_expiry() {
                            Some(expiry) => expiry,
                            None => continue,
                        };

                        let candidate = if tlc.is_offered() == for_remote {
                            if current_time > expiry {
                                Some((
                                    Unlock {
                                        unlock_type: i as u8,
                                        with_preimage: false,
                                        signature: [0u8; 65],
                                        preimage: None,
                                    },
                                    tlc.payment_amount,
                                    None,
                                ))
                            } else {
                                None
                            }
                        } else if let Some(preimage) =
                            verified_watch_preimage(store, self_node_id, &tracked_tlcs[i])
                        {
                            Some((
                                Unlock {
                                    unlock_type: i as u8,
                                    with_preimage: true,
                                    signature: [0u8; 65],
                                    preimage: Some(preimage),
                                },
                                tlc.payment_amount,
                                None,
                            ))
                        } else {
                            if current_time > expiry {
                                pending_tlcs_count =
                                    checked_sub_usize(pending_tlcs_count, 1, "pending TLC count")?;
                            }
                            None
                        };
                        if let Some(cand) = candidate {
                            if !external_signer {
                                unlock_option = Some(cand);
                                break;
                            }
                            let priority = tlc_candidate_priority(cand.0.with_preimage, cand.1);
                            if best_priority.is_none_or(|best| priority > best) {
                                best_priority = Some(priority);
                                unlock_option = Some(cand);
                            }
                        }
                    }

                    let base_witness = sw.to_witness();
                    if local_balance_unsettled && unlock_option.is_none() && pending_tlcs_count == 0
                    {
                        unlock_option = Some((
                            Unlock {
                                unlock_type: balance_unlock_type,
                                with_preimage: false,
                                signature: [0u8; 65],
                                preimage: None,
                            },
                            our_balance_amount,
                            channel_data.local_settlement_key.clone(),
                        ));
                    }

                    if let Some((unlock, unlock_amount, private_key)) = unlock_option {
                        debug!("unlock: {:?}, unlock_amount: {:?}", unlock, unlock_amount);
                        (unlock, unlock_amount, private_key, base_witness)
                    } else {
                        return Ok(None);
                    }
                }
            } else {
                return Err(Box::new(RpcError::Other(anyhow!(
                    "Found an invalid witness commitment cell {:?}",
                    commitment_cell
                ))));
            }
        }
        None => {
            if settlement_data.tlcs.len() != tracked_tlcs.len()
                || settlement_data.tlcs.iter().zip(tracked_tlcs).any(
                    |(settlement_tlc, tracked_tlc)| {
                        settlement_tlc_to_witness(settlement_tlc, for_remote) != tracked_tlc.witness
                    },
                )
            {
                warn!(
                    "Initial settlement data does not match the verified TLC identity mapping for channel {:?}",
                    channel_data.channel_id
                );
                return Ok(None);
            }
            let mut pending_tlcs_count = settlement_data.tlcs.len();
            let mut unlock_option: Option<(
                Unlock,
                u128,
                Option<Privkey>,
                EpochNumberWithFraction,
            )> = None;
            let mut best_priority: Option<(bool, u128)> = None;
            for (i, tlc) in settlement_data.tlcs.iter().enumerate() {
                let candidate = match (tlc.tlc_id.is_offered(), for_remote) {
                    (true, true) | (false, false) => {
                        let delay = mul_epoch_fraction(delay_epoch, 2, 3).ok_or_else(|| {
                            ArithmeticError::new("delay epoch calculation overflows".to_string())
                        })?;
                        if cell_header_epoch.to_rational() + delay.to_rational()
                            <= current_epoch.to_rational()
                            && current_time > tlc.expiry
                        {
                            Some((
                                Unlock {
                                    unlock_type: i as u8,
                                    with_preimage: false,
                                    signature: [0u8; 65],
                                    preimage: None,
                                },
                                tlc.payment_amount,
                                tlc.local_key.clone(),
                                delay,
                            ))
                        } else {
                            None
                        }
                    }
                    _ => {
                        let delay = mul_epoch_fraction(delay_epoch, 1, 3).ok_or_else(|| {
                            ArithmeticError::new("delay epoch calculation overflows".to_string())
                        })?;
                        if cell_header_epoch.to_rational() + delay.to_rational()
                            <= current_epoch.to_rational()
                        {
                            if let Some(preimage) =
                                verified_watch_preimage(store, self_node_id, &tracked_tlcs[i])
                            {
                                Some((
                                    Unlock {
                                        unlock_type: i as u8,
                                        with_preimage: true,
                                        signature: [0u8; 65],
                                        preimage: Some(preimage),
                                    },
                                    tlc.payment_amount,
                                    tlc.local_key.clone(),
                                    delay,
                                ))
                            } else {
                                if cell_header_epoch.to_rational() + delay_epoch.to_rational()
                                    <= current_epoch.to_rational()
                                    && current_time > tlc.expiry
                                {
                                    pending_tlcs_count = checked_sub_usize(
                                        pending_tlcs_count,
                                        1,
                                        "pending TLC count",
                                    )?;
                                }
                                None
                            }
                        } else {
                            None
                        }
                    }
                };
                if let Some(cand) = candidate {
                    if !external_signer {
                        unlock_option = Some(cand);
                        break;
                    }
                    let priority = tlc_candidate_priority(cand.0.with_preimage, cand.1);
                    if best_priority.is_none_or(|best| priority > best) {
                        best_priority = Some(priority);
                        unlock_option = Some(cand);
                    }
                }
            }

            let full_delay_matured = cell_header_epoch.to_rational() + delay_epoch.to_rational()
                <= current_epoch.to_rational();
            let base_witness = settlement_data_to_witness(
                settlement_data,
                for_remote,
                channel_data.local_settlement_pubkey(),
                channel_data.remote_settlement_key,
            );
            if unlock_option.is_none() && pending_tlcs_count == 0 {
                if !full_delay_matured {
                    debug!(
                        "Commitment cell: {:?} is not ready to settle local",
                        commitment_cell.out_point.tx_hash
                    );
                    return Ok(None);
                }
                unlock_option = Some((
                    Unlock {
                        unlock_type: if for_remote { 0xFF } else { 0xFE },
                        with_preimage: false,
                        signature: [0u8; 65],
                        preimage: None,
                    },
                    settlement_data.local_amount,
                    channel_data.local_settlement_key.clone(),
                    delay_epoch,
                ));
            }

            if let Some((unlock, unlock_amount, private_key, selected_delay)) = unlock_option {
                delay_epoch = selected_delay;
                debug!("unlock: {:?}, unlock_amount: {:?}", unlock, unlock_amount);
                (unlock, unlock_amount, private_key, base_witness)
            } else {
                return Ok(None);
            }
        }
    };

    let (key_purpose, unlock_key) = if unlock.unlock_type < 0xFE {
        tracked_tlcs
            .get(unlock.unlock_type as usize)
            .ok_or_else(|| anyhow!("missing tracked TLC for settlement unlock"))?
            .signing_key(
                settlement_data,
                &channel_data,
                for_remote,
                commitment_number,
            )?
    } else {
        (fiber_types::OnchainKeyPurpose::Settlement, unlock_key)
    };

    let fee_input_since = if unlock.unlock_type < 0xFE && !unlock.with_preimage {
        let tracked_tlc = tracked_tlcs
            .get(unlock.unlock_type as usize)
            .ok_or_else(|| anyhow!("missing tracked TLC for settlement unlock"))?;
        // The contract requires an absolute timestamp since >= the TLC expiry.
        // Reuse the verified witness's expiry so advancing chain median time
        // does not change the transaction awaiting an external signature.
        Htlc::build_from_witness(&tracked_tlc.witness).htlc_expiry
    } else {
        0
    };

    let mut new_commitment_lock_script_args = lock_script_args[0..36].to_vec();
    let new_script_hash = {
        let mut sw = SettlementWitness::build_from_witness(
            &[&[0x01], new_settlement_witness.as_slice()].concat(),
        )
        .expect("valid data");
        sw.unlocks.push(unlock.clone());
        sw.update();
        blake160(&sw.to_witness()).0
    };
    new_commitment_lock_script_args.extend_from_slice(&new_script_hash);
    new_commitment_lock_script_args.extend_from_slice(&[0x01]);
    new_commitment_lock_script_args.push(ChannelFeatures::V2.bits());

    let placeholder_witness_for_change = WitnessArgs::new_builder()
        .lock(Some(ckb_types::bytes::Bytes::from(vec![0u8; 65])).pack())
        .build();

    let required_expiry_since = (fee_input_since != 0).then_some(fee_input_since);

    if external_signer {
        let expected_witness = [
            XUDT_COMPATIBLE_WITNESS.as_slice(),
            &[1],
            new_settlement_witness.as_slice(),
            unlock.to_witness().as_slice(),
        ]
        .concat();
        if let fiber_types::WatchtowerSignerState::External(external) =
            store.get_watchtower_signer(self_node_id, &channel_data.channel_id)
        {
            let previous = external
                .signed_signatures
                .iter()
                .map(|(id, req)| (*id, &req.content, Some(req.signature)))
                .chain(
                    external
                        .pending_requests
                        .iter()
                        .map(|(id, req)| (*id, &req.content, None)),
                )
                .find_map(|(id, content, maybe_sig)| {
                    if !(content.key_purpose == key_purpose
                        && content
                            .transaction
                            .raw()
                            .inputs()
                            .get(0)
                            .is_some_and(|input| {
                                input.previous_output()
                                    == OutPoint::from(commitment_cell.out_point.clone())
                            })
                        && content
                            .transaction
                            .witnesses()
                            .get(0)
                            .is_some_and(|witness| {
                                witness.raw_data().as_ref() == expected_witness.as_slice()
                            }))
                    {
                        return None;
                    }
                    if let Some(sig) = maybe_sig {
                        if !channel_data
                            .expected_onchain_pubkey_with_settlements(
                                &content.key_purpose,
                                std::slice::from_ref(settlement_data),
                            )
                            .is_ok_and(|pk| {
                                super::verify_onchain_signature(&pk, content, &sig).is_ok()
                            })
                        {
                            return None;
                        }
                        let candidate_tx = apply_external_settlement_signature(
                            content.transaction.clone().into_view(),
                            sig,
                            unlock.with_preimage,
                        )
                        .ok()?;
                        let checked = verify_finalized(candidate_tx).ok()?;
                        return Some((id, content, Some(checked)));
                    }
                    verify_settlement_template(
                        &content.transaction.clone().into_view(),
                        &make_settlement_ctx(),
                    )
                    .ok()
                    .map(|()| (id, content, None))
                });
            if let Some((previous_id, content, maybe_checked)) = previous {
                if maybe_checked.is_some() {
                    return apply_existing_signed_settlement_tx(
                        events,
                        store,
                        self_node_id,
                        channel_data.channel_id,
                        previous_id,
                        content,
                        unlock.with_preimage,
                        verify_finalized,
                    );
                }
                let reused_tx = content.transaction.clone().into_view();
                return build_signed_settlement_tx(
                    events,
                    store,
                    self_node_id,
                    channel_data.channel_id,
                    reused_tx,
                    key_purpose,
                    unlock.with_preimage,
                    None,
                    signer,
                    Some(previous_id),
                    required_expiry_since,
                    verify_finalized,
                );
            }
            let now_ms = crate::now_timestamp_as_millis_u64();
            let (node_active, global_active, node_retry_after_ms) =
                store.watchtower_external_signing_stats(self_node_id);
            let effective_retry_after_ms = external.retry_after_ms.max(node_retry_after_ms);
            if now_ms < effective_retry_after_ms {
                warn!(
                    node_id = %self_node_id,
                    channel_id = %channel_data.channel_id,
                    retry_after_ms = effective_retry_after_ms,
                    "skipping new watchtower signing request during retry backoff"
                );
                return Ok(None);
            }
            let channel_active = external.pending_requests.len() + external.signed_signatures.len();
            let channel_cap_reached =
                channel_active >= MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_PER_CHANNEL;
            let node_cap_reached = node_active >= MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_PER_NODE;
            let global_cap_reached = global_active >= MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_GLOBAL;
            let has_same_outpoint_pending = external
                .pending_requests
                .values()
                .any(|req| request_spends_outpoint(&req.content, &commitment_outpoint));
            if (channel_cap_reached || node_cap_reached || global_cap_reached)
                && !has_same_outpoint_pending
            {
                if channel_cap_reached {
                    warn!(
                        channel_id = %channel_data.channel_id,
                        channel_active,
                        "skipping new watchtower signing request: per-channel cap reached"
                    );
                } else if node_cap_reached {
                    warn!(
                        node_id = %self_node_id,
                        channel_id = %channel_data.channel_id,
                        node_active,
                        "skipping new watchtower signing request: per-node cap reached"
                    );
                } else {
                    warn!(
                        node_id = %self_node_id,
                        channel_id = %channel_data.channel_id,
                        global_active,
                        "skipping new watchtower signing request: global cap reached"
                    );
                }
                return Ok(None);
            }
        }
    }

    if cell_output.type_().is_none() {
        let capacity: u64 = cell_output.capacity().unpack();
        if two_parties_all_settled {
            unlock_amount = capacity as u128;
        }
        let new_capacity = (capacity as u128).saturating_sub(unlock_amount) as u64;
        let payout_capacity =
            checked_sub_u64(capacity, new_capacity, "settlement payout capacity")?;
        let new_commitment_output = cell_output
            .clone()
            .as_builder()
            .lock(
                cell_output
                    .lock()
                    .as_builder()
                    .args(new_commitment_lock_script_args.pack())
                    .build(),
            )
            .capacity(new_capacity)
            .build();
        let settlement_output = CellOutput::new_builder()
            .lock(if external_signer {
                Script::default()
            } else {
                fee_provider_lock_script.clone()
            })
            .capacity(payout_capacity)
            .build();

        let witness_for_commitment_cell: Vec<u8> = [
            XUDT_COMPATIBLE_WITNESS.as_slice(),
            &[0x01],
            new_settlement_witness.as_slice(),
            unlock.to_witness().as_slice(),
        ]
        .concat();

        let input = if is_first_settlement {
            let since = Since::new(
                SinceType::EpochNumberWithFraction,
                delay_epoch.full_value(),
                true,
            )
            .value();
            CellInput::new_builder()
                .previous_output(commitment_cell.out_point.clone())
                .since(since)
                .build()
        } else {
            CellInput::new_builder()
                .previous_output(commitment_cell.out_point.clone())
                .build()
        };

        if external_signer {
            let mut template_builder = Transaction::default()
                .as_advanced_builder()
                .cell_deps(get_cell_deps_sync(vec![Contract::CommitmentLock], &None)?)
                .input(input);
            if !two_parties_all_settled {
                template_builder = template_builder
                    .output(new_commitment_output)
                    .output_data(Bytes::default());
            }
            let template_tx = template_builder
                .output(settlement_output)
                .output_data(Bytes::default())
                .witness(witness_for_commitment_cell.pack())
                .build();
            verify_settlement_template(&template_tx, &make_settlement_ctx())?;
            return build_signed_settlement_tx(
                events,
                store,
                self_node_id,
                channel_data.channel_id,
                template_tx,
                key_purpose,
                unlock.with_preimage,
                unlock_key,
                signer,
                None,
                required_expiry_since,
                verify_finalized,
            );
        }

        let settlement_output_occupied_capacity = settlement_output
            .occupied_capacity(Capacity::shannons(0))
            .map_err(|err| {
                ArithmeticError::new(format!(
                    "settlement output occupied capacity calculation failed: {}",
                    err
                ))
            })?
            .as_u64();

        let mut tx_builder = Transaction::default()
            .as_advanced_builder()
            .cell_deps(get_cell_deps_sync(
                vec![Contract::CommitmentLock, Contract::Secp256k1Lock],
                &None,
            )?)
            .input(input);
        if !two_parties_all_settled {
            tx_builder = tx_builder
                .output(new_commitment_output.clone())
                .output_data(Bytes::default());
        }
        tx_builder = tx_builder
            .output(settlement_output)
            .output_data(Bytes::default());
        tx_builder = build_settlement_transaction(
            tx_builder,
            witness_for_commitment_cell,
            placeholder_witness_for_change,
        );

        let fee_calculator = FeeCalculator::new(fee_rate);
        // use two inputs as the maximum fee provider cell inputs
        let fee = fee_calculator.fee(tx_size_with_extra_inputs(&tx_builder, 2)?);
        let min_outputs_plus_change = checked_add_u64(
            new_capacity,
            settlement_output_occupied_capacity,
            "settlement required capacity",
        )?;
        let required_capacity =
            checked_add_u64(min_outputs_plus_change, fee, "settlement required capacity")?;
        let min_total_capacity = required_capacity.saturating_sub(capacity);
        let mut query = CellQueryOptions::new_lock(fee_provider_lock_script);
        query.script_search_mode = Some(SearchMode::Exact);
        query.secondary_script_len_range = Some(ValueRangeOption::new_exact(0));
        query.data_len_range = Some(ValueRangeOption::new_exact(0));
        if min_total_capacity > 0 {
            query.min_total_capacity = min_total_capacity;
        }
        let mut fee_cells = WatchtowerFeeCellGuard::new(cell_collector);
        let (cells, _total_capacity) = fee_cells.collect_live_cells(&query)?;
        let mut inputs_capacity = capacity;
        for cell in cells {
            let input_capacity: u64 = cell.output.capacity().unpack();
            inputs_capacity = checked_add_u64(
                inputs_capacity,
                input_capacity,
                "settlement inputs capacity",
            )?;
            tx_builder = tx_builder.input(
                CellInput::new_builder()
                    .previous_output(cell.out_point)
                    .since(fee_input_since)
                    .build(),
            );
            let tx_size =
                u64::try_from(tx_builder.clone().build().data().serialized_size_in_block())
                    .map_err(|_| {
                        ArithmeticError::new("transaction size does not fit into u64".to_string())
                    })?;
            let fee = fee_calculator.fee(tx_size);
            let required_capacity =
                checked_add_u64(min_outputs_plus_change, fee, "settlement required capacity")?;
            if inputs_capacity >= required_capacity {
                let adjusted_settlement_output = change_output
                    .as_builder()
                    .capacity(
                        checked_sub_u64(
                            inputs_capacity,
                            new_capacity,
                            "settlement output capacity",
                        )
                        .and_then(|amount| {
                            checked_sub_u64(amount, fee, "settlement output capacity")
                        })?,
                    )
                    .build();
                let outputs = if two_parties_all_settled {
                    vec![adjusted_settlement_output]
                } else {
                    vec![new_commitment_output, adjusted_settlement_output]
                };
                let tx = tx_builder.set_outputs(outputs).build();
                let built = build_signed_settlement_tx(
                    events,
                    store,
                    self_node_id,
                    channel_data.channel_id,
                    tx,
                    key_purpose,
                    unlock.with_preimage,
                    unlock_key,
                    signer,
                    None,
                    None,
                    verify_finalized,
                )?;
                if let Some(checked_tx) = built.as_ref() {
                    fee_cells.keep_tx_inputs(checked_tx.as_tx());
                }
                return Ok(built);
            }
        }

        Err(Box::new(RpcError::Other(anyhow!("Not enough capacity"))))
    } else {
        let output_data = commitment_cell.output_data.as_ref().unwrap();
        if output_data.len() < 16 {
            return Err(Box::new(RpcError::Other(anyhow!("Invalid output data"))));
        }
        let amount = u128::from_le_bytes(output_data.as_bytes()[0..16].try_into().unwrap());
        let new_amount = amount.saturating_sub(unlock_amount);
        let mut new_commitment_output = cell_output
            .clone()
            .as_builder()
            .lock(
                cell_output
                    .lock()
                    .as_builder()
                    .args(new_commitment_lock_script_args.pack())
                    .build(),
            )
            .build();
        let new_commitment_output_data = new_amount.to_le_bytes().to_vec().pack();

        let settlement_output = CellOutput::new_builder()
            .lock(if external_signer {
                Script::default()
            } else {
                fee_provider_lock_script.clone()
            })
            .type_(cell_output.type_().clone())
            .build();
        let settlement_output_data = if two_parties_all_settled {
            amount
        } else {
            amount.saturating_sub(new_amount)
        }
        .to_le_bytes()
        .to_vec()
        .pack();
        let settlement_output_occupied_capacity = settlement_output
            .occupied_capacity(Capacity::bytes(settlement_output_data.raw_data().len()).unwrap())
            .expect("capacity does not overflow")
            .as_u64();
        let mut settlement_output = settlement_output
            .as_builder()
            .capacity(settlement_output_occupied_capacity)
            .build();

        let witness_for_commitment_cell: Vec<u8> = [
            XUDT_COMPATIBLE_WITNESS.as_slice(),
            &[0x01],
            new_settlement_witness.as_slice(),
            unlock.to_witness().as_slice(),
        ]
        .concat();

        let input = if is_first_settlement {
            let since = Since::new(
                SinceType::EpochNumberWithFraction,
                delay_epoch.full_value(),
                true,
            )
            .value();
            CellInput::new_builder()
                .previous_output(commitment_cell.out_point.clone())
                .since(since)
                .build()
        } else {
            CellInput::new_builder()
                .previous_output(commitment_cell.out_point.clone())
                .build()
        };

        let udt_type_script: Option<Script> =
            commitment_cell.output.type_.map(|script| script.into());

        let outputs_capacity: u64 = if unlock.unlock_type >= 0xFE {
            if two_parties_all_settled {
                let commitment_capacity = commitment_cell.output.capacity.value();
                if commitment_capacity < settlement_output_occupied_capacity && !external_signer {
                    return Err(Box::new(RpcError::Other(anyhow!(
                        "Commitment cell capacity ({commitment_capacity}) is smaller than UDT settlement output occupied capacity ({settlement_output_occupied_capacity})"
                    ))));
                }
                let final_capacity = commitment_capacity.max(settlement_output_occupied_capacity);
                settlement_output = settlement_output
                    .as_builder()
                    .capacity(final_capacity)
                    .build();
                final_capacity
            } else {
                let new_commitment_output_capacity = new_commitment_output
                    .occupied_capacity(Capacity::bytes(16).unwrap())
                    .map_err(|err| {
                        ArithmeticError::new(format!(
                            "commitment output occupied capacity calculation failed: {}",
                            err
                        ))
                    })?
                    .as_u64();
                new_commitment_output = new_commitment_output
                    .as_builder()
                    .capacity(new_commitment_output_capacity)
                    .build();

                let new_settlement_output_capacity = if external_signer {
                    let excess_capacity = checked_sub_u64(
                        commitment_cell.output.capacity.value(),
                        new_commitment_output_capacity,
                        "settlement output capacity",
                    )?;
                    excess_capacity.max(settlement_output_occupied_capacity)
                } else {
                    let settlement_output_capacity: u64 = settlement_output.capacity().unpack();
                    checked_add_u64(
                        settlement_output_capacity,
                        commitment_cell.output.capacity.value(),
                        "settlement output capacity",
                    )
                    .and_then(|amount| {
                        checked_sub_u64(
                            amount,
                            new_commitment_output_capacity,
                            "settlement output capacity",
                        )
                    })?
                };
                settlement_output = settlement_output
                    .as_builder()
                    .capacity(new_settlement_output_capacity)
                    .build();

                checked_add_u64(
                    new_settlement_output_capacity,
                    new_commitment_output_capacity,
                    "outputs capacity",
                )?
            }
        } else {
            checked_add_u64(
                settlement_output_occupied_capacity,
                commitment_cell.output.capacity.value(),
                "outputs capacity",
            )?
        };

        if external_signer {
            let mut template_builder = Transaction::default()
                .as_advanced_builder()
                .cell_deps(get_cell_deps_sync(
                    vec![Contract::CommitmentLock],
                    &udt_type_script,
                )?)
                .input(input);
            if !two_parties_all_settled {
                template_builder = template_builder
                    .output(new_commitment_output)
                    .output_data(new_commitment_output_data);
            }
            let template_tx = template_builder
                .output(settlement_output)
                .output_data(settlement_output_data)
                .witness(witness_for_commitment_cell.pack())
                .build();
            verify_settlement_template(&template_tx, &make_settlement_ctx())?;
            return build_signed_settlement_tx(
                events,
                store,
                self_node_id,
                channel_data.channel_id,
                template_tx,
                key_purpose,
                unlock.with_preimage,
                unlock_key,
                signer,
                None,
                required_expiry_since,
                verify_finalized,
            );
        }

        let mut tx_builder = Transaction::default()
            .as_advanced_builder()
            .cell_deps(get_cell_deps_sync(
                vec![Contract::CommitmentLock, Contract::Secp256k1Lock],
                &udt_type_script,
            )?)
            .input(input);

        if !two_parties_all_settled {
            tx_builder = tx_builder
                .output(new_commitment_output.clone())
                .output_data(new_commitment_output_data.clone());
        }

        tx_builder = tx_builder
            .output(settlement_output.clone())
            .output_data(settlement_output_data.clone())
            .output(change_output.clone())
            .output_data(Bytes::default());
        tx_builder = build_settlement_transaction(
            tx_builder,
            witness_for_commitment_cell,
            placeholder_witness_for_change,
        );

        let fee_calculator = FeeCalculator::new(fee_rate);
        // use two inputs as the maximum fee provider cell inputs
        let fee = fee_calculator.fee(tx_size_with_extra_inputs(&tx_builder, 2)?);

        let change_output_occupied_capacity = change_output
            .occupied_capacity(Capacity::shannons(0))
            .map_err(|err| {
                ArithmeticError::new(format!(
                    "change output occupied capacity calculation failed: {}",
                    err
                ))
            })?
            .as_u64();
        let required_min_capacity = checked_add_u64(
            change_output_occupied_capacity,
            outputs_capacity,
            "settlement min capacity",
        )
        .and_then(|amount| checked_add_u64(amount, fee, "settlement min capacity"))?;
        const MAX_LOCAL_SETTLEMENT_FEE_COLLECT_ROUNDS: usize = 64;
        let mut seen_outpoints = HashSet::from([OutPoint::from(commitment_cell.out_point.clone())]);
        let mut inputs_capacity = commitment_cell.output.capacity.value();
        let mut next_min_total_capacity =
            required_min_capacity.saturating_sub(inputs_capacity).max(1);
        let mut query = CellQueryOptions::new_lock(fee_provider_lock_script);
        query.script_search_mode = Some(SearchMode::Exact);
        query.secondary_script_len_range = Some(ValueRangeOption::new_exact(0));
        query.data_len_range = Some(ValueRangeOption::new_exact(0));

        let mut fee_cells = WatchtowerFeeCellGuard::new(cell_collector);
        for _ in 0..MAX_LOCAL_SETTLEMENT_FEE_COLLECT_ROUNDS {
            query.min_total_capacity = next_min_total_capacity;
            let (cells, _total_capacity) = fee_cells.collect_live_cells(&query)?;
            let mut added_new_cell = false;
            let mut last_required_capacity = required_min_capacity;
            for cell in cells {
                if !seen_outpoints.insert(cell.out_point.clone()) {
                    continue;
                }
                added_new_cell = true;
                let input_capacity: u64 = cell.output.capacity().unpack();
                inputs_capacity = checked_add_u64(
                    inputs_capacity,
                    input_capacity,
                    "settlement inputs capacity",
                )?;
                tx_builder = tx_builder.input(
                    CellInput::new_builder()
                        .previous_output(cell.out_point)
                        .since(fee_input_since)
                        .build(),
                );
                let tx_size =
                    u64::try_from(tx_builder.clone().build().data().serialized_size_in_block())
                        .map_err(|_| {
                            ArithmeticError::new(
                                "transaction size does not fit into u64".to_string(),
                            )
                        })?;
                let fee = fee_calculator.fee(tx_size);
                let required_capacity = checked_add_u64(
                    change_output_occupied_capacity,
                    outputs_capacity,
                    "settlement required capacity",
                )
                .and_then(|amount| checked_add_u64(amount, fee, "settlement required capacity"))?;
                last_required_capacity = required_capacity;
                if inputs_capacity >= required_capacity {
                    let new_change_output =
                        change_output
                            .as_builder()
                            .capacity(
                                checked_sub_u64(
                                    inputs_capacity,
                                    outputs_capacity,
                                    "change capacity",
                                )
                                .and_then(|amount| {
                                    checked_sub_u64(amount, fee, "change capacity")
                                })?,
                            )
                            .build();
                    let outputs = if two_parties_all_settled {
                        vec![settlement_output, new_change_output]
                    } else {
                        vec![new_commitment_output, settlement_output, new_change_output]
                    };
                    let outputs_data = if two_parties_all_settled {
                        vec![settlement_output_data, Bytes::default()]
                    } else {
                        vec![
                            new_commitment_output_data,
                            settlement_output_data,
                            Bytes::default(),
                        ]
                    };
                    let tx = tx_builder
                        .set_outputs(outputs)
                        .set_outputs_data(outputs_data)
                        .build();
                    let built = build_signed_settlement_tx(
                        events,
                        store,
                        self_node_id,
                        channel_data.channel_id,
                        tx,
                        key_purpose,
                        unlock.with_preimage,
                        unlock_key,
                        signer,
                        None,
                        None,
                        verify_finalized,
                    )?;
                    if let Some(checked_tx) = built.as_ref() {
                        fee_cells.keep_tx_inputs(checked_tx.as_tx());
                    }
                    return Ok(built);
                }
            }
            if !added_new_cell {
                break;
            }
            let next_fee = fee_calculator.fee(tx_size_with_extra_inputs(&tx_builder, 1)?);
            let next_required_capacity = checked_add_u64(
                change_output_occupied_capacity,
                outputs_capacity,
                "settlement next required capacity",
            )
            .and_then(|amount| {
                checked_add_u64(amount, next_fee, "settlement next required capacity")
            })?;
            next_min_total_capacity = next_required_capacity
                .max(last_required_capacity)
                .saturating_sub(inputs_capacity)
                .max(1);
        }

        Err(Box::new(RpcError::Other(anyhow!("Not enough capacity"))))
    }
}

fn lowest_priority_displaceable_pending(
    external: &fiber_types::WatchtowerExternalSignerState,
    commitment_outpoint: &OutPoint,
    candidate_priority: (bool, bool, u64),
    exclude: impl Fn(&fiber_types::OnchainSigningContent) -> bool,
) -> Option<Hash256> {
    external
        .pending_requests
        .iter()
        .filter(|(_, req)| {
            request_spends_outpoint(&req.content, commitment_outpoint) && !exclude(&req.content)
        })
        .min_by(|(id_a, req_a), (id_b, req_b)| {
            fiber_types::watchtower::pending_request_priority(req_a)
                .cmp(&fiber_types::watchtower::pending_request_priority(req_b))
                .then_with(|| id_b.cmp(id_a))
        })
        .and_then(|(id, req)| {
            (candidate_priority > fiber_types::watchtower::pending_request_priority(req))
                .then_some(*id)
        })
}

#[allow(clippy::too_many_arguments)]
fn build_signed_settlement_tx<S: WatchtowerStore, T, V>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: Hash256,
    tx: TransactionView,
    key_purpose: fiber_types::OnchainKeyPurpose,
    with_preimage: bool,
    unlock_key: Option<Privkey>,
    change_signer: &LocalSigner,
    existing_request_id: Option<Hash256>,
    required_expiry_since: Option<u64>,
    verify_finalized: V,
) -> Result<Option<T>, Box<dyn std::error::Error>>
where
    V: Fn(TransactionView) -> Result<T, TxInvariantViolation>,
{
    use fiber_types::{OnchainSigningContent, PendingWatchtowerRequest};

    let content = OnchainSigningContent {
        key_purpose,
        transaction: tx.data(),
    };

    let watchtower_signer = match store.get_watch_channel(node_id, &channel_id) {
        Some(channel) => WatchtowerSigner::from_channel_data(&channel),
        None => WatchtowerSigner::external(),
    };
    let outcome = watchtower_signer
        .request_onchain_with_key(content.clone(), unlock_key)
        .map_err(|e| Box::new(std::io::Error::other(e)) as Box<dyn std::error::Error>)?;
    match outcome {
        WatchtowerSignOutcome::Ready(signature) => {
            let signed_tx =
                apply_local_settlement_signature(tx, change_signer, signature, with_preimage)?;
            Ok(Some(verify_finalized(signed_tx)?))
        }
        WatchtowerSignOutcome::AwaitingExternal {
            request_id: _derived_request_id,
            content: awaiting,
        } => {
            let now_ms = crate::now_timestamp_as_millis_u64();
            let (node_active, global_active, node_retry_after_ms) = if existing_request_id.is_none()
            {
                store.watchtower_external_signing_stats(node_id)
            } else {
                (0, 0, 0)
            };
            let signing_scope = events.watchtower(node_id);
            let signing_update = signing_scope.prepare_update();
            let (applied, updated_state) = store.update_watchtower_signer(
                node_id,
                &channel_id,
                |state| -> Result<(Option<T>, Option<fiber_types::WatchtowerSignerState>), std::convert::Infallible> {
                    let fiber_types::WatchtowerSignerState::External(external) = state else {
                        warn!(
                            channel_id = %channel_id,
                            "watchtower settlement has no local key and no external signer state"
                        );
                        return Ok((None, None));
                    };

                    let verify_signed = |signed: &fiber_types::SignedWatchtowerRequest| {
                        let candidate_tx = apply_external_settlement_signature(
                            signed.content.transaction.clone().into_view(),
                            signed.signature,
                            with_preimage,
                        )
                        .ok()?;
                        verify_finalized(candidate_tx).ok()
                    };

                    if let Some(request_id) = existing_request_id {
                        let mut changed = false;
                        if let Some(signed) = external.signed_signatures.get(&request_id) {
                            let matches = signed.content == awaiting
                                || (signed.content.key_purpose == awaiting.key_purpose
                                    && fiber_types::validate_and_normalize_external_funding_watchtower_tx(
                                        &awaiting.transaction,
                                        &signed.content.transaction,
                                        required_expiry_since,
                                        None,
                                    )
                                    .is_ok());
                            if matches {
                                let Some(verified) = verify_signed(signed) else {
                                    warn!(
                                        channel_id = %channel_id,
                                        request_id = %request_id,
                                        "skipping signed watchtower settlement tx failing finalized invariant check"
                                    );
                                    return Ok((None, changed.then(|| state.clone())));
                                };
                                let signature = signed.signature;
                                let signed_transaction_hash =
                                    fiber_types::external_funding_watchtower_tx_hash(
                                        &signed.content.transaction,
                                    );
                                let new_last_applied =
                                    fiber_types::LastAppliedWatchtowerSignature {
                                        request_id,
                                        signature,
                                        signed_transaction_hash,
                                    };
                                let last_applied_changed =
                                    external.last_applied.as_ref() != Some(&new_last_applied);
                                if last_applied_changed {
                                    external.last_applied = Some(new_last_applied);
                                }
                                return Ok((
                                    Some(verified),
                                    (changed || last_applied_changed).then(|| state.clone()),
                                ));
                            }
                            external.signed_signatures.remove(&request_id);
                            if external
                                .last_applied
                                .as_ref()
                                .is_some_and(|a| a.request_id == request_id)
                            {
                                external.last_applied = None;
                            }
                            changed = true;
                        }

                        if let Some(pending) = external.pending_requests.get_mut(&request_id) {
                            if pending.content == awaiting
                                && pending.required_expiry_since == required_expiry_since
                            {
                                if pending.created_at_ms == 0 {
                                    pending.created_at_ms = now_ms;
                                }
                                return Ok((None, changed.then(|| state.clone())));
                            }
                            external.pending_requests.remove(&request_id);
                            if external
                                .last_applied
                                .as_ref()
                                .is_some_and(|a| a.request_id == request_id)
                            {
                                external.last_applied = None;
                            }
                            changed = true;
                        }
                        // The previously observed request_id disappeared before we acquired the
                        // write lock (e.g. concurrent expiry or channel remove + re-register).
                        // Never resurrect a retired request ID; let a fresh scan issue a new one.
                        return Ok((None, changed.then(|| state.clone())));
                    }

                    let awaiting_in0 = awaiting.transaction.raw().inputs().get(0);
                    let awaiting_w0 = awaiting.transaction.witnesses().get(0);
                    let same_unlock = |content: &fiber_types::OnchainSigningContent| {
                        content.transaction.raw().inputs().get(0) == awaiting_in0
                            && content.transaction.witnesses().get(0) == awaiting_w0
                    };

                    // A concurrent RPC submit may have landed in `signed_signatures` while this
                    // scan was building its template (`existing_request_id == None`). Apply any
                    // already-accepted matching signed tx instead of evicting it.
                    if let Some((signed_id, signed, verified)) =
                        external.signed_signatures.iter().find_map(|(&id, signed)| {
                            (same_unlock(&signed.content)
                                && (signed.content == awaiting
                                    || (signed.content.key_purpose == awaiting.key_purpose
                                        && fiber_types::validate_and_normalize_external_funding_watchtower_tx(
                                            &awaiting.transaction,
                                            &signed.content.transaction,
                                            required_expiry_since,
                                            None,
                                        )
                                        .is_ok())))
                                .then(|| verify_signed(signed).map(|v| (id, signed, v)))
                                .flatten()
                        })
                    {
                        let signature = signed.signature;
                        let signed_transaction_hash =
                            fiber_types::external_funding_watchtower_tx_hash(
                                &signed.content.transaction,
                            );
                        let new_last_applied = fiber_types::LastAppliedWatchtowerSignature {
                            request_id: signed_id,
                            signature,
                            signed_transaction_hash,
                        };
                        let changed = external.last_applied.as_ref() != Some(&new_last_applied);
                        if changed {
                            external.last_applied = Some(new_last_applied);
                        }
                        return Ok((Some(verified), changed.then(|| state.clone())));
                    }

                    // Reuse an identical active pending request if one already exists under the lock.
                    if let Some((_, pending)) =
                        external.pending_requests.iter_mut().find(|(_, pending)| {
                            pending.content == awaiting
                                && pending.required_expiry_since == required_expiry_since
                        })
                    {
                        if pending.created_at_ms == 0 {
                            pending.created_at_ms = now_ms;
                        }
                        return Ok((None, None));
                    }

                    // Strictly enforce per-channel and per-node retry backoff before inserting or
                    // displacing any request.
                    let effective_retry_after_ms = external.retry_after_ms.max(node_retry_after_ms);
                    if now_ms < effective_retry_after_ms {
                        return Ok((None, None));
                    }

                    let new_pending = PendingWatchtowerRequest {
                        content: awaiting,
                        created_at_ms: now_ms,
                        required_expiry_since,
                    };
                    let new_priority =
                        fiber_types::watchtower::pending_request_priority(&new_pending);

                    // Enforce per-channel / per-node / global caps under the write lock. When a
                    // cap is reached, allow displacing a strictly lower-priority unsigned
                    // `pending_requests` entry for the SAME `commitment_outpoint` (net active
                    // count delta = 0; NEVER evicting `signed_signatures`).
                    let same_unlock_removals = external
                        .pending_requests
                        .values()
                        .filter(|req| same_unlock(&req.content))
                        .count()
                        + external
                            .signed_signatures
                            .values()
                            .filter(|req| same_unlock(&req.content))
                            .count();
                    let channel_active_after_same_unlock = (external.pending_requests.len()
                        + external.signed_signatures.len())
                    .saturating_sub(same_unlock_removals);
                    let needs_displacement = channel_active_after_same_unlock
                        >= MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_PER_CHANNEL
                        || (same_unlock_removals == 0
                            && (node_active >= MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_PER_NODE
                                || global_active >= MAX_PENDING_EXTERNAL_SIGNING_REQUESTS_GLOBAL));
                    let displaced_id = if needs_displacement {
                        let Some(victim_id) = awaiting_in0.as_ref().and_then(|in0| {
                            lowest_priority_displaceable_pending(
                                external,
                                &in0.previous_output(),
                                new_priority,
                                same_unlock,
                            )
                        }) else {
                            warn!(
                                node_id = %node_id,
                                channel_id = %channel_id,
                                "skipping new watchtower signing request: cap reached with no lower-priority unsigned pending request to displace"
                            );
                            return Ok((None, None));
                        };
                        Some(victim_id)
                    } else {
                        None
                    };

                    // Drop any stale entries for the exact same commitment input + unlock witness
                    // (e.g. a mismatched key_purpose) and any displaced lower-priority unsigned
                    // entry before issuing a fresh request ID.
                    let mut removed_ids = HashSet::new();
                    if let Some(victim_id) = displaced_id {
                        external.pending_requests.remove(&victim_id);
                        removed_ids.insert(victim_id);
                    }
                    external.pending_requests.retain(|id, req| {
                        if same_unlock(&req.content) {
                            removed_ids.insert(*id);
                            false
                        } else {
                            true
                        }
                    });
                    external.signed_signatures.retain(|id, req| {
                        if same_unlock(&req.content) {
                            removed_ids.insert(*id);
                            false
                        } else {
                            true
                        }
                    });
                    if !removed_ids.is_empty()
                        && external
                            .last_applied
                            .as_ref()
                            .is_some_and(|a| removed_ids.contains(&a.request_id))
                    {
                        external.last_applied = None;
                    }

                    // Generate a fresh request ID per issuance so a delayed retry for an evicted
                    // attempt cannot consume the replacement request with stale funding inputs.
                    let request_id = loop {
                        let candidate = Hash256::from(rand::random::<[u8; 32]>());
                        let collides_last_applied = external
                            .last_applied
                            .as_ref()
                            .is_some_and(|a| a.request_id == candidate);
                        if candidate != Hash256::default()
                            && !removed_ids.contains(&candidate)
                            && !collides_last_applied
                            && !external.pending_requests.contains_key(&candidate)
                            && !external.signed_signatures.contains_key(&candidate)
                        {
                            break candidate;
                        }
                    };
                    external.pending_requests.insert(request_id, new_pending);
                    Ok((None, Some(state.clone())))
                },
            )?;
            finish_watchtower_signing_update(
                store,
                node_id,
                channel_id,
                signing_update,
                updated_state,
            );
            Ok(applied)
        }
    }
}

enum SignedSettlementCheck<T> {
    Verified(T),
    Defer(String),
    Retire(String),
}

fn verify_signed_settlement_tx<T, V>(
    signed_tx: TransactionView,
    signature: [u8; 65],
    with_preimage: bool,
    verify_finalized: &V,
) -> SignedSettlementCheck<T>
where
    V: Fn(TransactionView) -> Result<T, TxInvariantViolation>,
{
    let candidate_tx =
        match apply_external_settlement_signature(signed_tx, signature, with_preimage) {
            Ok(tx) => tx,
            Err(err) => return SignedSettlementCheck::Retire(err.to_string()),
        };
    match verify_finalized(candidate_tx) {
        Ok(verified) => SignedSettlementCheck::Verified(verified),
        Err(err) if err.is_transient() => SignedSettlementCheck::Defer(err.to_string()),
        Err(err) => SignedSettlementCheck::Retire(err.to_string()),
    }
}

/// Apply an already-accepted entry from `signed_signatures` without ever falling back to
/// inserting a client-funded (potentially >2-output) transaction into `pending_requests` if
/// the channel was concurrently removed and recreated.
#[allow(clippy::too_many_arguments)]
fn apply_existing_signed_settlement_tx<S: WatchtowerStore, T, V>(
    events: &crate::signing::SigningEvents,
    store: &S,
    node_id: &NodeId,
    channel_id: Hash256,
    request_id: Hash256,
    expected_content: &fiber_types::OnchainSigningContent,
    with_preimage: bool,
    verify_finalized: V,
) -> Result<Option<T>, Box<dyn std::error::Error>>
where
    V: Fn(TransactionView) -> Result<T, TxInvariantViolation>,
{
    let signing_scope = events.watchtower(node_id);
    let signing_update = signing_scope.prepare_update();
    let (applied, updated_state) = store.update_watchtower_signer(
        node_id,
        &channel_id,
        |state| -> Result<
            (Option<T>, Option<fiber_types::WatchtowerSignerState>),
            std::convert::Infallible,
        > {
            let fiber_types::WatchtowerSignerState::External(external) = state else {
                return Ok((None, None));
            };
            let Some(signed) = external.signed_signatures.get(&request_id) else {
                return Ok((None, None));
            };
            if &signed.content != expected_content {
                return Ok((None, None));
            }
            let signed_tx = signed.content.transaction.clone().into_view();
            let signature = signed.signature;
            let verified = match verify_signed_settlement_tx(
                signed_tx,
                signature,
                with_preimage,
                &verify_finalized,
            ) {
                SignedSettlementCheck::Verified(verified) => verified,
                SignedSettlementCheck::Defer(reason) => {
                    warn!(
                        channel_id = %channel_id,
                        request_id = %request_id,
                        "deferring immature signed watchtower settlement tx under lock: {reason}"
                    );
                    return Ok((None, None));
                }
                SignedSettlementCheck::Retire(reason) => {
                    warn!(
                        channel_id = %channel_id,
                        request_id = %request_id,
                        "retiring invalid signed watchtower settlement tx under lock: {reason}"
                    );
                    external.signed_signatures.remove(&request_id);
                    if external
                        .last_applied
                        .as_ref()
                        .is_some_and(|a| a.request_id == request_id)
                    {
                        external.last_applied = None;
                    }
                    return Ok((None, Some(state.clone())));
                }
            };
            let signed_transaction_hash =
                fiber_types::external_funding_watchtower_tx_hash(&signed.content.transaction);
            let new_last_applied = fiber_types::LastAppliedWatchtowerSignature {
                request_id,
                signature,
                signed_transaction_hash,
            };
            let changed = external.last_applied.as_ref() != Some(&new_last_applied);
            if changed {
                external.last_applied = Some(new_last_applied);
            }
            Ok((Some(verified), changed.then(|| state.clone())))
        },
    )?;
    finish_watchtower_signing_update(store, node_id, channel_id, signing_update, updated_state);
    Ok(applied)
}

fn splice_commitment_witness_signature(
    tx: &TransactionView,
    signature_bytes: [u8; 65],
    with_preimage: bool,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut settlement_witness = tx
        .witnesses()
        .get(0)
        .ok_or_else(|| anyhow!("missing witness at index 0"))?
        .raw_data()
        .to_vec();
    if with_preimage {
        let start = checked_sub_usize(settlement_witness.len(), 97, "settlement witness length")?;
        let end = checked_sub_usize(settlement_witness.len(), 32, "settlement witness length")?;
        settlement_witness.splice(start..end, signature_bytes);
    } else {
        let start = checked_sub_usize(settlement_witness.len(), 65, "settlement witness length")?;
        settlement_witness.splice(start.., signature_bytes);
    }
    Ok(settlement_witness)
}

fn apply_external_settlement_signature(
    tx: TransactionView,
    signature_bytes: [u8; 65],
    with_preimage: bool,
) -> Result<TransactionView, Box<dyn std::error::Error>> {
    let tx = tx.data().into_view();
    let settlement_witness =
        splice_commitment_witness_signature(&tx, signature_bytes, with_preimage)?;
    // Client already funded and signed any witness[1..]; never sign with operator change_signer.
    let mut witnesses = Vec::with_capacity(tx.witnesses().len());
    witnesses.push(settlement_witness.pack());
    witnesses.extend(tx.witnesses().into_iter().skip(1));
    Ok(tx.as_advanced_builder().set_witnesses(witnesses).build())
}

fn apply_local_settlement_signature(
    tx: TransactionView,
    change_signer: &LocalSigner,
    signature_bytes: [u8; 65],
    with_preimage: bool,
) -> Result<TransactionView, Box<dyn std::error::Error>> {
    let tx = tx.data().into_view();
    let settlement_witness =
        splice_commitment_witness_signature(&tx, signature_bytes, with_preimage)?;
    let witness = tx.witnesses().get(1).expect("get witness at index 1");
    let mut blake2b = new_blake2b();
    blake2b.update(tx.hash().as_slice());
    blake2b.update(&(witness.item_count() as u64).to_le_bytes());
    blake2b.update(&witness.raw_data());
    let mut message = [0u8; 32];
    blake2b.finalize(&mut message);
    let change_signature = change_signer.sign_recoverable(&message);
    let change_witness = WitnessArgs::new_builder()
        .lock(Some(ckb_types::bytes::Bytes::from(change_signature.to_vec())).pack())
        .build()
        .as_bytes();
    let witnesses = vec![settlement_witness.pack(), change_witness.pack()];
    Ok(tx.as_advanced_builder().set_witnesses(witnesses).build())
}

fn sign_tx(
    tx: TransactionView,
    signer: &LocalSigner,
) -> Result<TransactionView, Box<dyn std::error::Error>> {
    let tx = tx.data();
    let witness = tx.witnesses().get(1).expect("get witness at index 1");
    let mut blake2b = new_blake2b();
    blake2b.update(tx.calc_tx_hash().as_slice());
    blake2b.update(&(witness.item_count() as u64).to_le_bytes());
    blake2b.update(&witness.raw_data());
    let mut message = [0u8; 32];
    blake2b.finalize(&mut message);

    let signature_bytes = signer.sign_recoverable(&message);

    let witness = WitnessArgs::new_builder()
        .lock(Some(ckb_types::bytes::Bytes::from(signature_bytes.to_vec())).pack())
        .build();
    let witnesses = vec![
        tx.witnesses().get(0).expect("get witness at index 0"),
        witness.as_bytes().pack(),
    ];

    Ok(tx.as_advanced_builder().set_witnesses(witnesses).build())
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(all(test, feature = "watchtower"))]
#[path = "external_signing_tests.rs"]
mod external_signing_tests;
