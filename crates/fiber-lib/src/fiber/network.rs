use crate::fiber_types::{PaymentSessionKey, UpstreamTlcKey};
use crate::store::actor::StoreActorMessage;
use ckb_hash::blake2b_256;
use ckb_types::core::tx_pool::TxStatus;
use ckb_types::core::{EpochNumberWithFraction, TransactionView};
use ckb_types::packed::{self, Byte32, OutPoint, Script, Transaction};
use ckb_types::prelude::{IntoTransactionView, Pack, Unpack};
use ckb_types::H256;
use either::Either;
use once_cell::sync::OnceCell;
use ractor::concurrency::Duration;
use ractor::{
    call_t, Actor, ActorCell, ActorId, ActorProcessingErr, ActorRef, DerivedActorRef, RpcReplyPort,
    SupervisionEvent,
};
use rand::seq::{IndexedRandom, IteratorRandom};
use secp256k1::SECP256K1;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{self, Display};
use std::net::IpAddr;
#[cfg(test)]
use std::num::NonZeroUsize;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use strum::AsRefStr;
use tentacle::multiaddr::{MultiAddr, Protocol};
use tentacle::service::SessionType;
use tentacle::utils::extract_peer_id;
use tentacle::utils::TransportType;
use tentacle::{
    async_trait,
    builder::{MetaBuilder, ServiceBuilder},
    bytes::Bytes,
    context::SessionContext,
    context::{ProtocolContext, ProtocolContextMutRef, ServiceContext},
    multiaddr::Multiaddr,
    secio::PeerId,
    secio::SecioKeyPair,
    service::{
        ProtocolHandle, ProtocolMeta, ServiceAsyncControl, ServiceError, ServiceEvent,
        TargetProtocol,
    },
    traits::{ServiceHandle, ServiceProtocol},
    ProtocolId, SessionId,
};
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio_util::codec::length_delimited;
use tokio_util::task::TaskTracker;
use tracing::{debug, error, info, trace, warn};

pub(crate) const CHANNEL_REESTABLISH_INTERVAL: Duration = Duration::from_millis(10);

use super::channel::{
    get_funding_and_reserved_amount, reserved_capacity, AcceptChannelParameter, ChannelActor,
    ChannelActorMessage, ChannelActorStateStore, ChannelCommand, ChannelCommandWithId,
    ChannelEvent, ChannelInitializationParameter, ChannelOpenRecordStore, OpenChannelParameter,
    ProcessingChannelError, ProcessingChannelResult, RemoveTlcCommand, StopReason,
    DEFAULT_MAX_TLC_VALUE_IN_FLIGHT, PEER_CHANNEL_RESPONSE_TIMEOUT,
};
use super::channel_signer::{ChannelSigner, SubmitChannelSignatureCommand};
use super::config::{DEFAULT_JIT_FUNDING_TIMEOUT_SECONDS, DEFAULT_JIT_PREIMAGE_TIMEOUT_SECONDS};
use super::gossip::{
    get_latest_startup_broadcast_message_cursor, GossipActorMessage, GossipMessageStore,
    GossipMessageUpdates,
};
use super::graph::{ChannelInfo, NetworkGraph, NetworkGraphStateStore, OwnedChannelUpdateEvent};
use super::jit::{
    channel_confirmation_slack_ms, jit_channel_funding_amount,
    jit_self_funded_channel_funding_amount, IpBucket, JitInboundOpen, JitRegistration, JitSession,
    JIT_OFFLINE_HOLD_SAFETY_MARGIN_MS, POST_READY_SLACK_MS,
};
use super::types::{
    BroadcastMessageWithTimestamp, FiberMessage, ForwardTlcResult, GossipMessage, Init,
    JitChannelRegister, OpenChannelV2, JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
    JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE,
};
use super::{
    FiberConfig, InFlightCkbTxActor, InFlightCkbTxActorArguments, InFlightCkbTxActorMessage,
    InFlightCkbTxKind, ASSUME_NETWORK_ACTOR_ALIVE,
};
use crate::actors::log_actor_failed;
use crate::ckb::client::CkbChainClient;
use crate::ckb::config::UdtCfgInfosExt;
use crate::ckb::contracts::{
    check_udt_script, get_udt_info, get_udt_whitelist, is_udt_type_auto_accept,
};
use crate::ckb::{
    funding_tx_witnesses_complete_with_lock_groups, lock_group_leading_witness_indices,
    CkbChainMessage, FundingError, FundingRequest, FundingTx, GetShutdownTxResponse,
};
use crate::fiber::channel::{
    derive_temp_channel_id_from_tlc_key, tlc_expiry_delay, AddTlcResponse, ChannelActorState,
    ChannelEphemeralConfig, ChannelInitializationOperation, OfflineChannelRestoreMode,
    OpenChannelWithExternalFundingParameter, TxCollaborationCommand, TxUpdateCommand,
    MAX_TLC_NUMBER_IN_FLIGHT,
};
use crate::fiber::config::{
    DEFAULT_COMMITMENT_DELAY_EPOCHS, DEFAULT_TLC_EXPIRY_DELTA, MIN_TLC_EXPIRY_DELTA,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::fiber::delivery::{
    DeliveryDecision, HostedDeliveryPort, PaymentOutcomeDecision, PaymentOutcomeRequest,
    SettledPaymentOutcome,
};
use crate::fiber::delivery::{DeliveryDispatchError, TrampolineForwardingRequest};
use crate::fiber::fee::{
    check_open_channel_parameters, check_public_channel_udt_type_script_size,
    check_tlc_delta_with_epochs, check_tlc_fee_proportional_millionths,
};
use crate::fiber::gossip::{GossipConfig, GossipService, SubscribableGossipMessageStore};
use crate::fiber::onchain_tlc_reconcile::{
    collect_onchain_confirmed_payer_tlcs, collect_onchain_excluded_fulfilled_tlcs,
    collect_onchain_excluded_tlcs, collect_onchain_fulfilled_tlcs, collect_onchain_payer_failures,
    collect_onchain_received_timeout_settled_tlcs, collect_onchain_timeout_settled_tlcs,
    confirm_onchain_payer_fulfill, has_unresolved_onchain_tlcs, onchain_fulfilled_preimage,
    recover_shutdown_settlement_data_with_superseded, verify_and_select_settlement_data,
    OnChainConfirmedPayerTlc, OnChainTimeoutTlcRole,
};
use crate::fiber::payment::{
    can_recover_failed_mpp_part, can_recover_failed_mpp_session, JitFeeProbeState, PaymentActor,
    PaymentActorArguments, PaymentActorMessage, PaymentSessionExt, PaymentStartError,
    PaymentStartResult, PaymentTlcRemoveContext, SendPaymentCommand, SendPaymentData,
    SendPaymentWithRouterCommand,
};
use crate::fiber::peer_message_policy::{PeerMessageAdmission, PeerMessagePolicy};
use crate::fiber::types::{
    pubkey_to_tentacle, FiberChannelMessage, TrampolineHopPayload, TrampolineOnionPacket, TxAbort,
    TxSignatures,
};
use crate::fiber::{
    settle_tlc_set_command::{SettleOnChainFulfilledInvoiceCommand, TlcSettlement},
    SettleTlcSetCommand,
};
use crate::invoice::{
    CancelInvoiceError, CkbInvoice, CkbInvoiceStatus, Currency, InvoiceError, InvoiceStore,
    PreimageStore, SettleInvoiceError,
};
use crate::utils::actor::ActorHandleLogGuard;
use crate::{now_timestamp_as_millis_u64, Error};
use fiber_types::protocol::AnnouncedNodeName;
pub use fiber_types::HopRequire;
#[cfg(any(debug_assertions, test, feature = "bench"))]
use fiber_types::SessionRoute;
use fiber_types::{
    blake2b_hash_with_salt, is_tlc_key_derivation_safe, AddTlcCommand, AppliedFlags,
    AwaitingChannelReadyFlags, AwaitingTxSignaturesFlags, ChannelConnectivityState,
    ChannelFeatures, ChannelOpenRecord, ChannelOpenSignerMaterial, ChannelOpeningStatus,
    ChannelState, ChannelTlcInfo, CloseFlags, EcdsaSignature, EntityHex, FeatureVector, Hash256,
    InMemorySigner, NegotiatingFundingFlags, NodeAnnouncement, PaymentCustomRecords,
    PaymentSession, PaymentStatus, PeeledPaymentOnionPacket, PersistedJitCarveOut,
    PersistedJitOfflineHold, PersistedPreBroadcastJit, PersistentNetworkActorState, PrevTlcInfo,
    Privkey, Pubkey, PublicChannelInfo, RemoveTlcFulfill, RemoveTlcReason, RetryableTlcOperation,
    RevocationData, RouterHop, SettlementData, ShutdownSettlementRecord, ShuttingDownFlags, TLCId,
    TlcErr, TlcErrPacket, TlcErrorCode, UdtCfgInfos, WatchChannelKeys, NO_SHARED_SECRET,
};

pub const FIBER_PROTOCOL_ID: ProtocolId = ProtocolId::new(42);

pub const GOSSIP_PROTOCOL_ID: ProtocolId = ProtocolId::new(43);

pub const DEFAULT_CHAIN_ACTOR_TIMEOUT: u64 = 300000;

// TODO: make it configurable
pub const CKB_TX_TRACING_CONFIRMATIONS: u64 = 4;

pub const DEFAULT_PAYMENT_TRY_LIMIT: u32 = 5;

const ACTOR_HANDLE_WARN_THRESHOLD_MS: u64 = 15_000;

#[derive(Debug, Clone)]
struct OnChainTlcRemoveRelay {
    downstream_tlc_id: TLCId,
    forwarding_channel_id: Hash256,
    forwarding_tlc_id: u64,
    payment_hash: Hash256,
    reason: RemoveTlcReason,
}

pub(crate) fn onchain_upstream_removed_reason_matches(
    state: &ChannelActorState,
    tlc_id: u64,
    reason: &RemoveTlcReason,
) -> bool {
    state
        .tlc_state
        .get(&TLCId::Received(tlc_id))
        .and_then(|tlc| tlc.removed_reason.as_ref())
        .is_some_and(|removed_reason| removed_reason == reason)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[doc(hidden)]
pub enum BufferedTrampolineUpstreamStatus {
    /// The exact upstream TLC still exists and has no removal queued.
    Pending,
    /// The upstream channel is closed, or its TLC is absent, removed, or queued for removal.
    Removed,
    /// The channel is unavailable or the TLC belongs to another payment hash.
    Unknown,
}

pub(crate) fn buffered_trampoline_upstream_status(
    state: &ChannelActorState,
    payment_hash: Hash256,
    incoming_tlc_id: u64,
) -> BufferedTrampolineUpstreamStatus {
    if state.is_closed()
        || matches!(
            state.state,
            ChannelState::ShuttingDown(flags)
                if flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
        )
    {
        return BufferedTrampolineUpstreamStatus::Removed;
    }
    if state.retryable_tlc_operations.iter().any(|operation| {
        matches!(
            operation,
            RetryableTlcOperation::RemoveTlc(tlc_id, _)
                if *tlc_id == TLCId::Received(incoming_tlc_id)
        )
    }) {
        return BufferedTrampolineUpstreamStatus::Removed;
    }
    let Some(tlc) = state.tlc_state.get(&TLCId::Received(incoming_tlc_id)) else {
        return BufferedTrampolineUpstreamStatus::Removed;
    };
    if tlc.payment_hash != payment_hash {
        error!(
            "Refusing to settle mismatched upstream trampoline TLC: payment_hash={:?}, tlc_payment_hash={:?}, channel_id={:?}, tlc_id={:?}",
            payment_hash,
            tlc.payment_hash,
            state.id,
            incoming_tlc_id
        );
        return BufferedTrampolineUpstreamStatus::Unknown;
    }
    if tlc.removed_reason.is_none() {
        BufferedTrampolineUpstreamStatus::Pending
    } else {
        BufferedTrampolineUpstreamStatus::Removed
    }
}

fn buffered_trampoline_request_status<S: ChannelActorStateStore>(
    store: &S,
    request: &TrampolineForwardingRequest,
) -> BufferedTrampolineUpstreamStatus {
    store
        .get_channel_actor_state(&request.previous_tlc.prev_channel_id)
        .map(|channel| {
            buffered_trampoline_upstream_status(
                &channel,
                request.payment_hash,
                request.previous_tlc.prev_tlc_id,
            )
        })
        .unwrap_or(BufferedTrampolineUpstreamStatus::Unknown)
}

fn trampoline_upstream_tlc_needs_settlement(
    state: &ChannelActorState,
    payment_hash: Hash256,
    previous_tlc: &PrevTlcInfo,
) -> bool {
    !state.is_closed()
        && buffered_trampoline_upstream_status(state, payment_hash, previous_tlc.prev_tlc_id)
            == BufferedTrampolineUpstreamStatus::Pending
}

// (128 + 2) KB, 2 KB for custom records
pub const MAX_SERVICE_PROTOCOAL_DATA_SIZE: usize = 1024 * (128 + 2);
pub const MAX_CUSTOM_RECORDS_SIZE: usize = 2 * 1024; // 2 KB

// This is a temporary way to document that we assume the chain actor is always alive.
// We may later relax this assumption. At the moment, if the chain actor fails, we
// should panic with this message, and later we may find all references to this message
// to make sure that we handle the case where the chain actor is not alive.
const ASSUME_CHAIN_ACTOR_ALWAYS_ALIVE_FOR_NOW: &str =
    "We currently assume that chain actor is always alive, but it failed. This is a known issue.";

pub(crate) const ASSUME_NETWORK_MYSELF_ALIVE: &str = "network actor myself alive";

const ASSUME_GOSSIP_ACTOR_ALIVE: &str = "gossip actor must be alive";

// The duration for which we will try to maintain the number of peers in connection.
const MAINTAINING_CONNECTIONS_INTERVAL: Duration = Duration::from_secs(1200);

// The duration for which we will check all channels.
#[cfg(debug_assertions)]
// use a short interval for debugging build
pub(crate) const CHECK_CHANNELS_INTERVAL: Duration = Duration::from_secs(3);
#[cfg(not(debug_assertions))]
pub(crate) const CHECK_CHANNELS_INTERVAL: Duration = Duration::from_secs(60);

const CHECK_CHANNELS_SHUTDOWN_INTERVAL: Duration = Duration::from_secs(300);

// The duration for which we will check peer init messages.
const CHECK_PEER_INIT_INTERVAL: Duration = Duration::from_secs(20);

#[cfg(debug_assertions)]
const PEER_RECONNECT_BACKOFF_BASE: Duration = Duration::from_secs(1);
#[cfg(not(debug_assertions))]
const PEER_RECONNECT_BACKOFF_BASE: Duration = Duration::from_secs(2);
const PEER_RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(60);

// While creating a network graph from the gossip messages, we will load current gossip messages
// in the store and process them. We will load all current messages and get the latest cursor.
// The problem is that we can't guarantee that the messages are in order, that is to say it is
// possible that messages with smaller cursor may arrive at the store from the time we create
// the graph. So we have to subscribe to gossip messages with a cursor slightly smaller than
// current latest cursor. This parameter is the difference between the cursor we use to subscribe
// and the latest cursor.
const MAX_GRAPH_MISSING_BROADCAST_MESSAGE_TIMESTAMP_DRIFT: Duration =
    Duration::from_secs(60 * 60 * 2);

/// Maximum number of tries for a single funding step (initial try plus follow-up attempts after
/// transient failures). `retry_count` passed to handlers is zero-based (0 = first try).
const FUNDING_RETRY_MAX_TOTAL_ATTEMPTS: u32 = 5;
const FUNDING_RETRY_BASE_MILLIS: u64 = 2000;
const FUNDING_RETRY_MAX_MILLIS: u64 = 60_000;

/// Debounce interval for payment retry scans triggered by ChannelReady
/// (e.g. after reestablish). Prevents resource exhaustion when a peer
/// rapidly reconnects/reestablishes.
const CHANNEL_READY_RETRY_DEBOUNCE_MS: u64 = 60_000;
// Startup MPP recovery may need any newly usable route, not just its old channel.
// Coalesce reconnect bursts globally without delaying that recovery for a full minute.
const MPP_RECOVERY_RETRY_DEBOUNCE_MS: u64 = 10_000;

/// An owned permit for one inbound Fiber frame admitted into the NetworkActor.
///
/// The permit keeps the frame's message and byte capacity occupied while it is queued or being
/// processed. Dropping it returns that capacity to the global Fiber ingress budget.
pub struct FiberIngressPermit {
    peer_message_policy: Arc<StdMutex<PeerMessagePolicy>>,
    bytes: u64,
}

impl fmt::Debug for FiberIngressPermit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FiberIngressPermit")
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl Drop for FiberIngressPermit {
    fn drop(&mut self) {
        match self.peer_message_policy.lock() {
            Ok(mut policy) => policy.release_ingress(self.bytes),
            Err(poisoned) => poisoned.into_inner().release_ingress(self.bytes),
        }
    }
}

#[derive(Debug)]
enum InboundFiberAdmission {
    Admitted(FiberIngressPermit),
    Disconnect,
    Ban,
}

fn admit_inbound_fiber_message(
    peer_message_policy: &Arc<StdMutex<PeerMessagePolicy>>,
    peer: &Pubkey,
    bytes: u64,
    now_ms: u64,
) -> InboundFiberAdmission {
    let decision = peer_message_policy
        .lock()
        .expect("peer message policy lock")
        .admit(peer, bytes, now_ms);
    match decision {
        PeerMessageAdmission::Allow => InboundFiberAdmission::Admitted(FiberIngressPermit {
            peer_message_policy: peer_message_policy.clone(),
            bytes,
        }),
        PeerMessageAdmission::Disconnect => InboundFiberAdmission::Disconnect,
        PeerMessageAdmission::Ban => InboundFiberAdmission::Ban,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChannelReadyRetryScanDecision {
    ScanNow,
    ScheduleTrailing(Duration),
    AlreadyScheduled,
}

fn decide_mpp_recovery_scan(
    last_scan: &mut Option<u64>,
    trailing_scheduled: &mut bool,
    now: u64,
) -> ChannelReadyRetryScanDecision {
    if *trailing_scheduled {
        return ChannelReadyRetryScanDecision::AlreadyScheduled;
    }
    if let Some(last) = *last_scan {
        let elapsed = now.saturating_sub(last);
        if elapsed < MPP_RECOVERY_RETRY_DEBOUNCE_MS {
            *trailing_scheduled = true;
            return ChannelReadyRetryScanDecision::ScheduleTrailing(Duration::from_millis(
                MPP_RECOVERY_RETRY_DEBOUNCE_MS - elapsed,
            ));
        }
    }
    *last_scan = Some(now);
    ChannelReadyRetryScanDecision::ScanNow
}

fn decide_channel_ready_retry_scan(
    last_channel_ready_scan: &mut HashMap<OutPoint, u64>,
    pending_channel_ready_retry_scans: &mut HashSet<OutPoint>,
    channel_outpoint: OutPoint,
    now: u64,
) -> ChannelReadyRetryScanDecision {
    let should_scan = last_channel_ready_scan
        .get(&channel_outpoint)
        .is_none_or(|last| now.saturating_sub(*last) >= CHANNEL_READY_RETRY_DEBOUNCE_MS);

    if should_scan {
        last_channel_ready_scan.insert(channel_outpoint.clone(), now);
        pending_channel_ready_retry_scans.remove(&channel_outpoint);
        return ChannelReadyRetryScanDecision::ScanNow;
    }

    if !pending_channel_ready_retry_scans.insert(channel_outpoint.clone()) {
        return ChannelReadyRetryScanDecision::AlreadyScheduled;
    }

    let elapsed = last_channel_ready_scan
        .get(&channel_outpoint)
        .map(|last| now.saturating_sub(*last))
        .unwrap_or(0);
    let remaining = CHANNEL_READY_RETRY_DEBOUNCE_MS.saturating_sub(elapsed);

    ChannelReadyRetryScanDecision::ScheduleTrailing(Duration::from_millis(remaining))
}

fn funding_retry_delay(retry_count: u32) -> Duration {
    let shift = retry_count.min(63);
    let factor = 1u64 << shift;
    let delay = FUNDING_RETRY_BASE_MILLIS.saturating_mul(factor);
    Duration::from_millis(delay.min(FUNDING_RETRY_MAX_MILLIS))
}

fn should_reconcile_closed_channel_without_live_actor(channel_state: ChannelState) -> bool {
    matches!(
        channel_state,
        ChannelState::Closed(flags)
            if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                && flags.intersects(
                    CloseFlags::UNCOOPERATIVE_LOCAL | CloseFlags::UNCOOPERATIVE_REMOTE
                )
    )
}

fn matches_cooperative_close_tx(state: &ChannelActorState, tx_hash: &Byte32) -> bool {
    state
        .session
        .closing
        .as_ref()
        .and_then(|close| close.transaction.as_ref())
        .is_some_and(|closing_tx| &closing_tx.calc_tx_hash() == tx_hash)
}

fn is_waiting_local_force_close_confirmation(state: &ChannelActorState) -> bool {
    matches!(
        state.state,
        ChannelState::ShuttingDown(flags)
            if flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
    ) && !state.session.closing.as_ref().is_some_and(|close| {
        !close.superseded_by_force_close
            && close.transaction.is_some()
            && close.remote_response.is_some()
    })
}

fn onchain_upstream_relay_already_handled(
    channel_state: &ChannelActorState,
    forwarding_tlc_id: u64,
    reason: &RemoveTlcReason,
    onchain_outcome_recorded: bool,
) -> bool {
    if channel_state.is_closed()
        && channel_state.is_waiting_onchain_settlement()
        && matches!(reason, RemoveTlcReason::RemoveTlcFulfill(_))
    {
        // A force-closed upstream channel still awaiting on-chain settlement may already have a
        // matching `removed_reason` before the watchtower durably receives `PreimageCreated`.
        // Keep retrying until an on-chain outcome is recorded or settlement finishes.
        return onchain_outcome_recorded;
    }
    if onchain_upstream_removed_reason_matches(channel_state, forwarding_tlc_id, reason) {
        return true;
    }
    channel_state.is_closed()
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn count_active_hosted_tlcs(channel: &ChannelActorState) -> usize {
    let pending_delivery = usize::from(channel.has_pending_tlc_delivery());
    // Cooperative close cannot settle TLCs on-chain, and any closed channel that is no longer
    // waiting for on-chain settlement has already completed reconciliation (even if a settled TLC
    // record remains after finalization deletes `shutdown_settlement_record`).
    if let ChannelState::Closed(flags) = channel.state {
        if flags.contains(CloseFlags::COOPERATIVE) || !channel.is_waiting_onchain_settlement() {
            return pending_delivery;
        }
    }
    // Failed/cancelled TLCs remain in `tlc_state` with `removed_confirmed_at` and
    // `AppliedFlags::REMOVE` until the next commitment calls `clean_up_failed_tlcs`.
    let active_tlcs = channel
        .tlc_state
        .all_tlcs()
        .filter(|tlc| {
            !(tlc.removed_confirmed_at.is_some()
                && tlc.applied_flags.contains(AppliedFlags::REMOVE))
        })
        .count();
    active_tlcs.max(pending_delivery)
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_channel_in_progress_for_hosted_eviction(channel: &ChannelActorState) -> bool {
    // Terminal closed rows remain in SQLite with historical commitment/TLC fields that are
    // never cleared once the actor stops; only unfinished on-chain settlement or pending TLC
    // result deliveries keep a closed channel non-idle.
    if matches!(channel.state, ChannelState::Closed(_)) {
        return channel.is_waiting_onchain_settlement() || channel.has_pending_tlc_delivery();
    }
    let awaiting_external_sig = channel.signing_context.awaiting_signature().is_some();
    (is_pending_channel_state(&channel.state) && !awaiting_external_sig)
        || matches!(channel.state, ChannelState::ShuttingDown(_))
        || channel.tlc_state.waiting_ack
        || (!awaiting_external_sig
            && (channel.session.pending_incoming.is_some()
                || channel.session.pending_ack.is_some()))
        || !channel.retryable_tlc_operations.is_empty()
        || !channel.waiting_forward_tlc_tasks.is_empty()
        || !channel.pending_replay_updates.is_empty()
}

#[cfg(not(target_arch = "wasm32"))]
const HOSTED_TENANT_IDLE_BARRIER_TIMEOUT_MS: u64 = 200;
#[cfg(not(target_arch = "wasm32"))]
const HOSTED_TENANT_CHILD_STOP_TIMEOUT: Duration = Duration::from_millis(200);

#[cfg(not(target_arch = "wasm32"))]
async fn stop_children_and_wait_all(
    parent: &ActorCell,
    reason: Option<String>,
    timeout: Option<Duration>,
) {
    use futures::stream::{FuturesUnordered, StreamExt};

    let children = parent.get_children();
    if children.is_empty() {
        return;
    }
    let deadline = timeout.map(|to| tokio::time::Instant::now() + to);
    let mut tasks = FuturesUnordered::new();
    for child in children {
        let reason = reason.clone();
        tasks.push(async move {
            if child.get_status() == ractor::ActorStatus::Stopped {
                return;
            }
            let remaining =
                deadline.map(|d| d.saturating_duration_since(tokio::time::Instant::now()));
            if matches!(remaining, Some(rem) if rem.is_zero()) {
                child.stop(reason);
                return;
            }
            if let Err(ractor::RactorErr::Messaging(_)) =
                child.stop_and_wait(reason, remaining).await
            {
                // `ractor`'s `stop_and_wait` returns `Messaging` without waiting when `stop()` was
                // already called on the child. Poll briefly until `ActorStatus::Stopped` rather
                // than calling `wait()` twice on a one-shot notify.
                while child.get_status() != ractor::ActorStatus::Stopped {
                    let wait_slice = match deadline {
                        Some(d) => {
                            let rem = d.saturating_duration_since(tokio::time::Instant::now());
                            if rem.is_zero() {
                                break;
                            }
                            rem.min(Duration::from_millis(5))
                        }
                        None => Duration::from_millis(5),
                    };
                    tokio::time::sleep(wait_slice).await;
                }
            }
        });
    }
    while tasks.next().await.is_some() {}
}

#[cfg(test)]
mod tests;

/// Handles a `FundingError` with retry logic.  If the error is temporary and
/// retries remain, schedules a delayed retry via `send_after` using the
/// provided `retry_msg_fn` and returns `false`.  Otherwise logs the exhaustion
/// and returns `true` so the caller can perform its own abort.
fn schedule_funding_retry(
    myself: &FiberActorRef,
    err: &FundingError,
    retry_count: u32,
    channel_id: Hash256,
    operation: &str,
    retry_msg_fn: impl FnOnce(u32) -> FiberActorCommand + Send + 'static,
) -> bool {
    let attempt = retry_count + 1;
    error!(
        "Failed to {} (attempt {}/{}): {}",
        operation, attempt, FUNDING_RETRY_MAX_TOTAL_ATTEMPTS, err
    );
    if err.is_temporary() && attempt < FUNDING_RETRY_MAX_TOTAL_ATTEMPTS {
        let delay = funding_retry_delay(retry_count);
        warn!(
            "Temporary {} error, scheduling retry in {:?} (next attempt {}/{})",
            operation,
            delay,
            attempt + 1,
            FUNDING_RETRY_MAX_TOTAL_ATTEMPTS
        );
        let myself = myself.clone();
        myself.send_after(delay, move || {
            FiberActorMessage::new_command(retry_msg_fn(retry_count + 1))
        });
        false
    } else {
        if err.is_temporary() {
            error!(
                "Exhausted {} attempts for {}, aborting channel {:?}",
                FUNDING_RETRY_MAX_TOTAL_ATTEMPTS, operation, channel_id
            );
        }
        true
    }
}

static CHAIN_HASH_INSTANCE: OnceCell<Hash256> = OnceCell::new();

pub fn init_chain_hash(chain_hash: Hash256) {
    CHAIN_HASH_INSTANCE
        .set(chain_hash)
        .expect("init_chain_hash should only be called once");
}

pub fn get_chain_hash() -> Hash256 {
    CHAIN_HASH_INSTANCE.get().cloned().unwrap_or_default()
}

pub(crate) fn check_chain_hash(chain_hash: &Hash256) -> Result<(), Error> {
    if chain_hash == &get_chain_hash() {
        Ok(())
    } else {
        Err(Error::InvalidChainHash(*chain_hash, get_chain_hash()))
    }
}

fn compute_peer_reconnect_delay(attempt: u32) -> Duration {
    let shift = attempt.min(10);
    let factor = 1u32 << shift;
    PEER_RECONNECT_BACKOFF_BASE
        .checked_mul(factor)
        .unwrap_or(PEER_RECONNECT_BACKOFF_MAX)
        .min(PEER_RECONNECT_BACKOFF_MAX)
}

/// The index of active channels for each peer.
/// Note we maintain peer to channel index no matter the peer is connected or not.
#[derive(Clone, Default)]
pub struct PeerChannelIndex {
    inner: Arc<StdRwLock<PeerChannelIndexState>>,
}

#[derive(Default)]
struct PeerChannelIndexState {
    // Map from peer pubkey to the set of active channel ids
    peer_channels_map: HashMap<Pubkey, HashSet<Hash256>>,
    // Map from peer id to pubkey, used for dialing with peer id and maintaining peer reconnect backoff.
    peer_id_to_pubkey_map: HashMap<PeerId, Pubkey>,
    // Map from channel id to peer pubkey.
    channel_id_to_peer_map: HashMap<Hash256, Pubkey>,
    // Channel actors that have been accepted/created but have not reached ChannelReady yet.
    opening_channels: HashSet<Hash256>,
}

impl PeerChannelIndexState {
    fn build<S>(store: &S) -> Self
    where
        S: ChannelActorStateStore,
    {
        let mut peer_channels_map = HashMap::<Pubkey, HashSet<Hash256>>::new();
        let mut opening_channels = HashSet::new();
        for (pubkey, channel_id, channel_state) in store.get_active_channel_states(None) {
            peer_channels_map
                .entry(pubkey)
                .or_default()
                .insert(channel_id);
            if is_pending_channel_state(&channel_state) {
                opening_channels.insert(channel_id);
            }
        }
        let peer_id_to_pubkey_map = peer_channels_map
            .keys()
            .map(|pubkey| {
                let peer_id = pubkey_to_tentacle(*pubkey).peer_id();
                (peer_id, *pubkey)
            })
            .collect();
        let channel_id_to_peer_map = peer_channels_map
            .iter()
            .flat_map(|(pubkey, channels)| {
                channels
                    .iter()
                    .map(move |channel_id| (*channel_id, *pubkey))
            })
            .collect();
        Self {
            peer_channels_map,
            peer_id_to_pubkey_map,
            channel_id_to_peer_map,
            opening_channels,
        }
    }
}

impl PeerChannelIndex {
    pub(crate) fn build<S>(store: &S) -> Self
    where
        S: ChannelActorStateStore,
    {
        Self {
            inner: Arc::new(StdRwLock::new(PeerChannelIndexState::build(store))),
        }
    }

    pub(crate) fn add_channel(&self, pubkey: Pubkey, channel_id: Hash256) {
        let mut state = self.inner.write().expect("peer channel index write lock");
        state
            .peer_channels_map
            .entry(pubkey)
            .or_default()
            .insert(channel_id);
        let peer_id = pubkey_to_tentacle(pubkey).peer_id();
        state.peer_id_to_pubkey_map.entry(peer_id).or_insert(pubkey);
        state
            .channel_id_to_peer_map
            .entry(channel_id)
            .or_insert(pubkey);
    }

    pub(crate) fn remove_channel(&self, pubkey: &Pubkey, channel_id: &Hash256) {
        let mut state = self.inner.write().expect("peer channel index write lock");
        let mut is_empty = false;
        if let Some(channels) = state.peer_channels_map.get_mut(pubkey) {
            channels.remove(channel_id);
            if channels.is_empty() {
                is_empty = true;
            }
        }
        state.channel_id_to_peer_map.remove(channel_id);
        state.opening_channels.remove(channel_id);
        if is_empty {
            let peer_id = pubkey_to_tentacle(*pubkey).peer_id();
            state.peer_channels_map.remove(pubkey);
            state.peer_id_to_pubkey_map.remove(&peer_id);
        }
    }

    pub(crate) fn has_channels(&self, pubkey: &Pubkey) -> bool {
        self.inner
            .read()
            .expect("peer channel index read lock")
            .peer_channels_map
            .contains_key(pubkey)
    }

    pub(crate) fn has_channel(&self, pubkey: &Pubkey, channel_id: &Hash256) -> bool {
        self.inner
            .read()
            .expect("peer channel index read lock")
            .peer_channels_map
            .get(pubkey)
            .map(|channels| channels.contains(channel_id))
            .unwrap_or(false)
    }

    pub(crate) fn get_channels(&self, pubkey: &Pubkey) -> Option<HashSet<Hash256>> {
        self.inner
            .read()
            .expect("peer channel index read lock")
            .peer_channels_map
            .get(pubkey)
            .cloned()
    }

    pub(crate) fn replace_channel(&self, pubkey: Pubkey, old: Hash256, new: Hash256) {
        let mut state = self.inner.write().expect("peer channel index write lock");
        if let Some(channels) = state.peer_channels_map.get_mut(&pubkey) {
            channels.remove(&old);
            channels.insert(new);
            state.channel_id_to_peer_map.remove(&old);
            state.channel_id_to_peer_map.insert(new, pubkey);
            if state.opening_channels.remove(&old) {
                state.opening_channels.insert(new);
            }
        }
    }

    pub(crate) fn mark_channel_opening(&self, channel_id: Hash256) {
        self.inner
            .write()
            .expect("peer channel index write lock")
            .opening_channels
            .insert(channel_id);
    }

    pub(crate) fn mark_channel_ready(&self, channel_id: &Hash256) {
        self.inner
            .write()
            .expect("peer channel index write lock")
            .opening_channels
            .remove(channel_id);
    }

    pub(crate) fn opening_channel_count(&self) -> usize {
        self.inner
            .read()
            .expect("peer channel index read lock")
            .opening_channels
            .len()
    }

    pub(crate) fn opening_channel_count_by_peer(&self, pubkey: &Pubkey) -> usize {
        let state = self.inner.read().expect("peer channel index read lock");
        state.peer_channels_map.get(pubkey).map_or(0, |channels| {
            channels
                .iter()
                .filter(|channel_id| state.opening_channels.contains(channel_id))
                .count()
        })
    }

    pub(crate) fn get_pubkey(&self, peer_id: &PeerId) -> Option<Pubkey> {
        self.inner
            .read()
            .expect("peer channel index read lock")
            .peer_id_to_pubkey_map
            .get(peer_id)
            .cloned()
    }

    pub(crate) fn get_peer_by_channel_id(&self, channel_id: &Hash256) -> Option<Pubkey> {
        self.inner
            .read()
            .expect("peer channel index read lock")
            .channel_id_to_peer_map
            .get(channel_id)
            .cloned()
    }
}

pub(crate) fn is_pending_channel_state(state: &ChannelState) -> bool {
    matches!(
        state,
        ChannelState::NegotiatingFunding(_)
            | ChannelState::CollaboratingFundingTx(_)
            | ChannelState::SigningCommitment(_)
            | ChannelState::AwaitingTxSignatures(_)
            | ChannelState::AwaitingChannelReady(_)
    )
}

#[derive(Debug)]
pub enum PeerDisconnectReason {
    /// User request disconnection.
    Requested,
    /// Init message timeout.
    InitMessageTimeout,
    /// Chain hash mismatch.
    ChainHashMismatch,
    /// Peer does not support the required Fiber features.
    IncompatibleFeatures,
    /// Duplicate Init message.
    DuplicateInitMessage,
    /// Gossip peer temporarily banned.
    Banned,
}

#[derive(Debug, Clone, Copy)]
pub enum PeerReconnectTrigger {
    Disconnected,
    DialError,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerConnectSource {
    Manual,
    Automatic,
}

#[derive(Debug)]
pub struct OpenChannelResponse {
    pub channel_id: Hash256,
}

#[derive(Debug)]
pub struct AcceptChannelResponse {
    pub old_channel_id: Hash256,
    pub new_channel_id: Hash256,
}

/// A channel that has been received from a remote peer but not yet accepted locally.
/// These are held in `to_be_accepted_channels` waiting for a manual `accept_channel` call.
#[derive(Debug, Clone)]
pub struct PendingAcceptChannel {
    /// The temporary channel ID assigned by the initiator.
    pub channel_id: Hash256,
    /// The public key of the channel initiator.
    pub pubkey: Pubkey,
    /// The amount of CKB or UDT the initiator is contributing to the channel.
    pub funding_amount: u128,
    /// UDT type script, if this is a UDT channel.
    pub udt_type_script: Option<Script>,
    /// The commitment delay the initiator chose, as an EpochNumberWithFraction in u64 format.
    pub commitment_delay_epoch: u64,
    /// Timestamp (milliseconds since UNIX epoch) when this channel request was received.
    pub created_at: u64,
}

#[derive(Debug)]
pub struct SendPaymentResponse {
    pub payment_hash: Hash256,
    /// The preimage learned from a successful attempt, if the payment completed.
    pub payment_preimage: Option<Hash256>,
    pub status: PaymentStatus,
    pub created_at: u64,
    pub last_updated_at: u64,
    pub failed_error: Option<String>,
    #[cfg(not(target_arch = "wasm32"))]
    // Written by the payment data plane; only the hosted delivery path reads it.
    #[cfg_attr(not(feature = "lsp"), allow(dead_code))]
    pub(crate) failed_error_code: Option<TlcErrorCode>,
    pub custom_records: Option<PaymentCustomRecords>,
    pub fee: u128,
    #[cfg(any(debug_assertions, test, feature = "bench"))]
    pub routers: Vec<SessionRoute>,
}

/// What kind of local information should be broadcasted to the network.
#[derive(Debug)]
pub enum LocalInfoKind {
    NodeAnnouncement,
}

#[derive(Debug, Clone)]
pub struct NodeInfoResponse {
    pub node_name: Option<AnnouncedNodeName>,
    pub node_id: Pubkey,
    pub addresses: Vec<MultiAddr>,
    pub features: FeatureVector,
    pub chain_hash: Hash256,
    pub open_channel_auto_accept_min_ckb_funding_amount: u64,
    pub auto_accept_channel_ckb_funding_amount: u64,
    pub tlc_expiry_delta: u64,
    pub tlc_min_value: u128,
    pub tlc_fee_proportional_millionths: u128,
    pub channel_count: u32,
    pub pending_channel_count: u32,
    pub peers_count: u32,
    pub synced_to_graph: Option<bool>,
    pub udt_cfg_infos: UdtCfgInfos,
}

/// The information about a peer connected to the node.
#[derive(Clone, Serialize, Deserialize, Debug)]
pub struct PeerInfo {
    /// The identity public key of the peer (also known as `node_id`).
    pub pubkey: Pubkey,

    /// The multi-address associated with the connecting peer.
    /// Note: this is only the address which used for connecting to the peer, not all addresses of the peer.
    /// The `graph_nodes` in Graph rpc module will return all addresses of the peer.
    pub address: MultiAddr,
}

#[derive(Debug, Clone)]
pub struct SendOnionPacketCommand {
    pub upstream_tlc_key: Option<UpstreamTlcKey>,
    pub peeled_onion_packet: PeeledPaymentOnionPacket,
    // We are currently forwarding a previous tlc. The previous tlc's channel id, tlc id
    // and the fee paid are included here.
    pub previous_tlc: Option<PrevTlcInfo>,
    pub payment_hash: Hash256,
    pub attempt_id: Option<u64>,
}

#[cfg(test)]
#[derive(Debug)]
pub enum TestFiberMessageKind {
    TxUpdate,
    TxSignatures,
    AddTlc,
    CommitmentSigned,
    RevokeAndAck,
    ReestablishChannel,
    ClosingSigned,
    Shutdown,
    /// Preserve the CS/RAA stream order when simulating a lost response.
    CommitmentOrAck,
}

#[cfg(test)]
#[derive(Debug)]
pub struct TestFiberMessageHold {
    pub target: Pubkey,
    pub channel_id: Hash256,
    pub kind: TestFiberMessageKind,
    pub remaining: NonZeroUsize,
}

#[cfg(test)]
impl TestFiberMessageHold {
    fn matches(&self, message: &FiberMessageWithTarget) -> bool {
        if message.target != self.target {
            return false;
        }
        let FiberMessage::ChannelNormalOperation(channel_message) = &message.message else {
            return false;
        };
        if channel_message.get_channel_id() != self.channel_id {
            return false;
        }
        matches!(
            (&self.kind, channel_message),
            (
                TestFiberMessageKind::CommitmentOrAck,
                FiberChannelMessage::CommitmentSignedV2(_) | FiberChannelMessage::RevokeAndAckV2(_)
            ) | (
                TestFiberMessageKind::TxUpdate,
                FiberChannelMessage::TxUpdate(_)
            ) | (
                TestFiberMessageKind::TxSignatures,
                FiberChannelMessage::TxSignatures(_)
            ) | (TestFiberMessageKind::AddTlc, FiberChannelMessage::AddTlc(_))
                | (
                    TestFiberMessageKind::CommitmentSigned,
                    FiberChannelMessage::CommitmentSignedV2(_)
                )
                | (
                    TestFiberMessageKind::RevokeAndAck,
                    FiberChannelMessage::RevokeAndAckV2(_)
                )
                | (
                    TestFiberMessageKind::Shutdown,
                    FiberChannelMessage::ShutdownV2(_)
                )
                | (
                    TestFiberMessageKind::ClosingSigned,
                    FiberChannelMessage::ClosingSignedV2(_)
                )
                | (
                    TestFiberMessageKind::ReestablishChannel,
                    FiberChannelMessage::ReestablishChannelV2(_)
                )
        )
    }
}

/// The durable effect that allows an on-chain source TLC to be removed.
#[derive(Debug)]
pub enum OnChainTlcRemoveCompletion {
    /// The payer attempt and aggregate payment outcome have been persisted.
    Payer,
    /// The upstream channel accepted or durably queued the removal.
    Forwarded {
        channel_id: Hash256,
        tlc_id: u64,
        result: Result<(), ProcessingChannelError>,
    },
}

/// Terms returned by the network actor when building a JIT invoice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JitInvoiceTerms {
    pub open_fee: u128,
    pub min_amount: u128,
    pub self_funded_reserve: bool,
    pub receiver_pays_open_fee: bool,
    pub has_ready_channel: bool,
    pub local_ckb_reserve: u64,
    pub local_tlc_min_value: u128,
    pub receiver_max_amount: Option<u128>,
}

fn extract_ip_from_multiaddr(addr: &Multiaddr) -> Option<IpAddr> {
    addr.iter().find_map(|proto| match proto {
        Protocol::Ip4(ip) => Some(IpAddr::V4(ip)),
        Protocol::Ip6(ip) => Some(IpAddr::V6(ip)),
        _ => None,
    })
}

/// Commands owned by the public P2P runtime.
///
/// A hosted tenant actor never accepts this type, which prevents public peer,
/// gossip, and announcement work from entering a tenant mailbox.
#[derive(Debug, AsRefStr)]
pub enum PublicNetworkCommand {
    // Connect to a peer, and optionally also save the peer to the peer store.
    ConnectPeer(
        Multiaddr,
        bool,
        PeerConnectSource,
        Option<RpcReplyPort<Result<(), String>>>,
    ),
    // Connect to a peer via pubkey, resolving address from local graph/saved state.
    // The optional TransportType filters addresses by transport type (e.g. Wss for WASM).
    ConnectPeerWithPubkey(
        Pubkey,
        Option<TransportType>,
        PeerConnectSource,
        RpcReplyPort<Result<(), String>>,
    ),
    DisconnectPeer(
        Pubkey,
        PeerDisconnectReason,
        Option<RpcReplyPort<Result<(), String>>>,
    ),
    SeedPeerReconnectBackoff(PeerId, PeerReconnectTrigger),
    PeerReconnectBackoffTick(PeerId, u32),
    // Save the address of a peer to the peer store, the address here must be a valid
    // multiaddr with the peer id.
    SavePeerAddress(Multiaddr),
    // Remove queued save addresses for a peer when dialing fails.
    RemovePendingSavePeerAddress(PeerId),
    // We need to maintain a certain number of peers connections to keep the network running.
    MaintainConnections,
    // Check peer send us Init message in an expected time, otherwise disconnect with the peer.
    CheckPeerInit(Pubkey, SessionId),
    // Pace persisted channel reestablishment without blocking the NetworkActor. The channel ids
    // stay in one heap allocation while each continuation only moves the Vec header.
    ReestablishChannels(Pubkey, SessionId, Vec<Hash256>),
    // Broadcast our BroadcastMessage to the network.
    BroadcastMessages(Vec<BroadcastMessageWithTimestamp>),
    // Broadcast local information to the network.
    BroadcastLocalInfo(LocalInfoKind),
    NodeInfo((), RpcReplyPort<Result<NodeInfoResponse, String>>),
    ListPeers((), RpcReplyPort<Result<Vec<PeerInfo>, String>>),
    #[cfg(not(target_arch = "wasm32"))]
    SetDeliveryPort(Arc<dyn HostedDeliveryPort>),
    #[cfg(any(debug_assertions, feature = "bench"))]
    UpdateFeatures(FeatureVector),
}

/// Commands owned by the Fiber channel, payment, and invoice data plane.
///
/// Commands that require a public P2P runtime belong to [`PublicNetworkCommand`]
/// instead. Keeping the two enums disjoint makes a hosted tenant incapable of
/// receiving public-runtime work at the type level.
#[derive(Debug, AsRefStr)]
pub enum FiberActorCommand {
    /// Observe persisted payment proof within the owning session.
    PaymentTlcUpdated(PaymentSessionKey),
    /// Complete a closed channel's durably queued local Add.
    CompleteClosedLocalAdd {
        channel_id: Hash256,
        command: Box<AddTlcCommand>,
        reply: RpcReplyPort<Result<(), String>>,
    },
    /// Bind an outbox entry to the exact payer execution.
    GetV2PaymentExecution(PaymentSessionKey, Option<u64>, RpcReplyPort<Option<u32>>),
    /// Relay a durable V2 removal effect.
    RelayV2RemoveEffect {
        channel_id: Hash256,
        tlc: Box<fiber_types::TlcInfo>,
        execution: Option<u32>,
    },
    /// Register a co-located Fiber endpoint. Messages to this peer are
    /// delivered directly to its actor without Tentacle encoding or a socket.
    RegisterInProcessPeer {
        pubkey: Pubkey,
        actor: FiberActorRef,
        features: FeatureVector,
        reply: RpcReplyPort<Result<(), String>>,
    },
    /// Start channel reestablishment after both directions of an in-process
    /// route have been registered.
    ActivateInProcessPeer(Pubkey, RpcReplyPort<Result<(), String>>),
    /// Remove a previously registered co-located Fiber endpoint.
    UnregisterInProcessPeer(Pubkey),
    /// Disconnect the peer of a local channel whose external-signing buffer overflowed.
    DisconnectPeerForChannelOverflow(Hash256),
    // Check hold tlcs that have expired and need to be removed.
    CheckChannels,
    // Timeout a hold tlc
    TimeoutHoldTlc(Hash256, Hash256, u64),
    // Settle tlc set by given a list of `(channel_id, tlc_id)`
    SettleTlcSet(Hash256, Vec<(Hash256, u64)>),
    // Settle hold tlc set saved for a payment hash when a new TLC arrives.
    SettleHoldTlcSet(Hash256),
    // Retry settling a hold tlc set after the invoice has already been marked Received.
    SettleReceivedHoldTlcSet(Hash256),
    // Settle an invoice from received TLCs already reconciled as fulfilled on-chain.
    SettleOnChainFulfilledInvoice(Hash256),
    /// Reconcile one origin-payer attempt from a channel-scoped on-chain fulfill proof.
    ReconcileOnChainPayerTlc {
        channel_id: Hash256,
        tlc_id: TLCId,
        payment_hash: Hash256,
        attempt_id: u64,
        payment_preimage: Hash256,
        reply: RpcReplyPort<Result<(), String>>,
    },
    /// Relay a RemoveTlc for an on-chain-resolved downstream TLC to its upstream channel.
    /// The downstream TLC is finalized only after this is delivered or durably queued.
    RelayOnChainTlcRemove {
        downstream_channel_id: Hash256,
        downstream_tlc_id: TLCId,
        forwarding_channel_id: Hash256,
        forwarding_tlc_id: u64,
        payment_hash: Hash256,
        reason: RemoveTlcReason,
    },
    /// Completion of the durable effects of an on-chain TLC removal.
    OnChainTlcRemoveCompleted {
        downstream_channel_id: Hash256,
        downstream_tlc_id: TLCId,
        payment_hash: Hash256,
        reason: RemoveTlcReason,
        completion: OnChainTlcRemoveCompletion,
    },
    /// Completion of an asynchronously forwarded RemoveTlc command.
    RemoveTlcResult {
        channel_id: Hash256,
        tlc_id: u64,
        hold_payment_hash: Option<Hash256>,
        result: Result<(), ProcessingChannelError>,
    },
    /// Test-only actuators. The payload and its handlers live in `tests`.
    #[cfg(test)]
    Test(crate::tests::TestCommand),
    // For internal use and debugging only. Most of the messages requires some
    // changes to local state. Even if we can send a message to a peer, some
    // part of the local state is not changed.
    SendFiberMessage(FiberMessageWithTarget),
    /// Open a JIT channel for a trampoline payment that has no route.
    MaybeOpenJitChannel(Hash256, Pubkey),
    /// Funding transaction for an open planned by `MaybeOpenJitChannel`.
    /// The third field carries the carved-out receiver reserve (shannons) for
    /// self-funded reserve pre-broadcast JIT channels; the fourth carries the
    /// receiver-paid JIT open fee deducted from the initial payment.
    OpenPlannedJitChannel(Hash256, Box<OpenChannelCommand>, Option<u64>, u128),
    /// Timeout waiting for receiver preimage on a pre-broadcast JIT channel.
    PreBroadcastJitTimeout(Hash256, Hash256),
    /// Broadcast an authorized pre-broadcast JIT funding tx immediately after preimage acceptance.
    BroadcastPreBroadcastJit(Hash256),
    /// Open fee and carve-out policy confirmed by the liquidity node for an asset, for a JIT invoice.
    /// Returns `Ok(None)` when the asset is not JIT-configured on this receiver.
    GetJitInvoiceTerms(
        Option<Script>,
        u128,
        bool,
        RpcReplyPort<Result<Option<JitInvoiceTerms>, String>>,
    ),
    /// A received TLC was removed. Drop a JIT open that was waiting on it.
    JitUpstreamTlcRemoved(Hash256),
    /// Deadline reached for an incoming payment held while its JIT receiver was offline.
    JitOfflineHoldTimeout(Hash256),
    // Open a channel to a peer.
    OpenChannel(
        OpenChannelCommand,
        RpcReplyPort<Result<OpenChannelResponse, String>>,
    ),
    // Abandon a channel, channel_id maybe temp_channel_id or normal channel_id
    AbandonChannel(Hash256, RpcReplyPort<Result<(), String>>),
    // Accept a channel to a peer.
    AcceptChannel(
        AcceptChannelCommand,
        RpcReplyPort<Result<AcceptChannelResponse, String>>,
    ),
    // Send a command to a channel.
    ControlFiberChannel(ChannelCommandWithId),
    /// Submit an external channel signature to the owning channel actor.
    SubmitChannelSignature(
        SubmitChannelSignatureCommand,
        RpcReplyPort<Result<fiber_types::SubmitSignatureOutcome, String>>,
    ),
    #[cfg(any(test, feature = "bench"))]
    GetChannelActor(Hash256, RpcReplyPort<Option<ActorRef<ChannelActorMessage>>>),
    // Send an onion packet to the next hop. The `PeeledPaymentOnionPacket::current` contains
    // the hop data for the current node.
    SendPaymentOnionPacket(SendOnionPacketCommand, RpcReplyPort<Result<(), TlcErr>>),
    UpdateChannelFunding(Hash256, Transaction, FundingRequest),
    VerifyFundingTx {
        peer: Pubkey,
        local_tx: Transaction,
        remote_tx: Transaction,
        funding_cell_lock_script: Script,
        funding_udt_type_script: Option<Script>,
        funding_source_lock_script: Option<Script>,
        funding_fee_rate: u64,
        reply: RpcReplyPort<Result<(), FundingError>>,
    },
    SignFundingTx(Pubkey, Hash256, Transaction, Option<Vec<Vec<u8>>>),
    RetryUpdateChannelFunding(Hash256, Transaction, FundingRequest, u32),
    RetrySignFundingTx(Pubkey, Hash256, Transaction, Option<Vec<Vec<u8>>>, u32),
    NotifyFundingTx(Transaction),
    CheckChannelsShutdown,
    CheckChannelShutdown(Hash256, RpcReplyPort<Result<(), String>>),
    RemoteForceShutdownChannel(Hash256, Option<GetShutdownTxResponse>),
    // Payment related commands
    SendPayment(
        SendPaymentCommand,
        RpcReplyPort<Result<SendPaymentResponse, String>>,
    ),
    // Send payment with router
    SendPaymentWithRouter(
        SendPaymentWithRouterCommand,
        RpcReplyPort<Result<SendPaymentResponse, String>>,
    ),
    // Get Payment Session for query payment status and errors
    GetPayment(
        PaymentSessionKey,
        RpcReplyPort<Result<SendPaymentResponse, String>>,
    ),
    #[cfg(not(target_arch = "wasm32"))]
    GetHostedTenantActivity(RpcReplyPort<HostedTenantActivity>),
    /// Atomically checks whether this hosted tenant runtime is idle (including an
    /// asynchronous FIFO barrier across live child `ChannelActor`s) and stops the
    /// actor only if `gate` is still pending and wins acceptance.
    ///
    /// Returns `Ok(())` when the actor begins stopping, or `Err(reason)` when the
    /// tenant is busy. If the caller times out and cancels `gate` (or drops `reply`)
    /// before acceptance, the actor aborts teardown and remains running.
    #[cfg(not(target_arch = "wasm32"))]
    TryStopHostedTenantIfIdle {
        gate: Arc<HostedTenantEvictionGate>,
        reply: RpcReplyPort<Result<(), String>>,
    },
    /// Internal phase-2 continuation of [`Self::TryStopHostedTenantIfIdle`], sent
    /// back to the hosted tenant actor once all child `ChannelActor` idle barriers
    /// complete so it can re-verify `start_epoch`, `gate`, and `all_channels_idle`
    /// before stopping.
    #[cfg(not(target_arch = "wasm32"))]
    FinishTryStopHostedTenantIfIdle {
        gate: Arc<HostedTenantEvictionGate>,
        start_epoch: u64,
        all_channels_idle: bool,
        reply: RpcReplyPort<Result<(), String>>,
    },
    InspectBufferedTrampolineUpstream {
        request: TrampolineForwardingRequest,
        reply: RpcReplyPort<BufferedTrampolineUpstreamStatus>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    DispatchBufferedTrampoline {
        request: TrampolineForwardingRequest,
        reply: RpcReplyPort<Result<(), DeliveryDispatchError>>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    CompleteTrampolineAdmission {
        request: TrampolineForwardingRequest,
        decision: Result<DeliveryDecision, String>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    ReconcileBufferedTrampolineSettlement {
        session_key: PaymentSessionKey,
        reply: RpcReplyPort<Result<(), String>>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    FailBufferedTrampoline {
        request: TrampolineForwardingRequest,
        reason: String,
        error_code: TlcErrorCode,
        reply: RpcReplyPort<Result<bool, String>>,
    },
    /// Continue settlement after the LSP has durably accepted this session's outcome.
    #[cfg(not(target_arch = "wasm32"))]
    SettleLspPaymentOutcome {
        session: Box<PaymentSession>,
        last_error_packet: Option<TlcErrPacket>,
    },
    // Build a payment router with the given hops
    BuildPaymentRouter(
        BuildRouterCommand,
        RpcReplyPort<Result<PaymentRouter, String>>,
    ),
    // Get the count of inflight payments
    GetInflightPaymentCount(RpcReplyPort<Result<u32, String>>),

    AddInvoice(
        CkbInvoice,
        Option<Hash256>,
        RpcReplyPort<Result<(), InvoiceError>>,
    ),
    GetInvoice(
        Hash256,
        RpcReplyPort<Result<(CkbInvoice, CkbInvoiceStatus), InvoiceError>>,
    ),

    SettleInvoice(
        Hash256,
        Hash256,
        RpcReplyPort<Result<(), SettleInvoiceError>>,
    ),
    CancelInvoice(Hash256, RpcReplyPort<Result<(), CancelInvoiceError>>),

    // Get all inbound channel requests that are waiting for `accept_channel`
    GetPendingAcceptChannels(RpcReplyPort<Result<Vec<PendingAcceptChannel>, String>>),
    // Open a channel with external funding - the funding transaction will be returned
    // for the user to sign with their own wallet.
    /// Tenant-only opening, serialized by the tenant's Fiber actor.
    OpenTenantChannel {
        command: OpenChannelWithExternalFundingCommand,
        /// Pre-evaluated admission rejection (e.g. watchtower quota exceeded), enforced only when
        /// starting a new opening rather than reusing an existing in-flight opening.
        admission_error: Option<String>,
        reply: RpcReplyPort<Result<fiber_json_types::OpenChannelWithExternalFundingResult, String>>,
    },
    OpenChannelWithExternalFunding(
        OpenChannelWithExternalFundingCommand,
        RpcReplyPort<Result<OpenChannelWithExternalFundingResponse, String>>,
    ),
    // Submit a signed funding transaction for external funding.
    SubmitSignedFundingTx {
        channel_id: Hash256,
        signed_tx: Transaction,
        reply: RpcReplyPort<Result<Hash256, String>>,
    },
}

pub fn sign_network_message(private_key: &Privkey, message: [u8; 32]) -> EcdsaSignature {
    debug!(
        "Signing message with node private key: message {:?}, public key {:?}",
        message,
        private_key.pubkey()
    );
    private_key.sign(message)
}

#[derive(Debug)]
pub struct OpenChannelCommand {
    pub pubkey: Pubkey,
    pub funding_amount: u128,
    pub public: bool,
    pub one_way: bool,
    pub shutdown_script: Option<Script>,
    pub funding_udt_type_script: Option<Script>,
    pub commitment_fee_rate: Option<u64>,
    pub commitment_delay_epoch: Option<EpochNumberWithFraction>,
    pub funding_fee_rate: Option<u64>,
    pub tlc_expiry_delta: Option<u64>,
    pub tlc_min_value: Option<u128>,
    pub tlc_fee_proportional_millionths: Option<u128>,
    pub max_tlc_value_in_flight: Option<u128>,
    pub max_tlc_number_in_flight: Option<u64>,
}

serde_with::serde_conv!(
    EpochFraction,
    EpochNumberWithFraction,
    |epoch: &EpochNumberWithFraction| epoch.full_value(),
    |raw: u64| -> Result<EpochNumberWithFraction, std::convert::Infallible> {
        Ok(EpochNumberWithFraction::from_full_value(raw))
    }
);

/// Command to open a channel with external funding.
/// Similar to OpenChannelCommand, but the user will sign the funding transaction
/// with their own wallet instead of having the node sign automatically.
#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpenChannelWithExternalFundingCommand {
    pub pubkey: Pubkey,
    #[serde_as(as = "fiber_types::U128Hex")]
    pub funding_amount: u128,
    pub public: bool,
    /// Required for external funding - the script to receive funds when channel closes.
    #[serde_as(as = "EntityHex")]
    pub shutdown_script: Script,
    /// The lock script that controls the funding cells (user's wallet lock script).
    #[serde_as(as = "EntityHex")]
    pub funding_lock_script: Script,
    /// Optional extra cell deps required to use `funding_lock_script`.
    #[serde_as(as = "Vec<EntityHex>")]
    pub funding_lock_script_cell_deps: Vec<packed::CellDep>,
    #[serde_as(as = "Option<EntityHex>")]
    pub funding_udt_type_script: Option<Script>,
    pub commitment_fee_rate: Option<u64>,
    #[serde_as(as = "Option<EpochFraction>")]
    pub commitment_delay_epoch: Option<EpochNumberWithFraction>,
    pub funding_fee_rate: Option<u64>,
    pub tlc_expiry_delta: Option<u64>,
    #[serde_as(as = "Option<fiber_types::U128Hex>")]
    pub tlc_min_value: Option<u128>,
    #[serde_as(as = "Option<fiber_types::U128Hex>")]
    pub tlc_fee_proportional_millionths: Option<u128>,
    #[serde_as(as = "Option<fiber_types::U128Hex>")]
    pub max_tlc_value_in_flight: Option<u128>,
    pub max_tlc_number_in_flight: Option<u64>,
    pub external_channel_signer: Option<ChannelOpenSignerMaterial>,
}
#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuildRouterCommand {
    /// the amount of the payment, the unit is Shannons for non UDT payment
    pub amount: Option<u128>,
    #[serde_as(as = "Option<EntityHex>")]
    pub udt_type_script: Option<Script>,
    pub hops_info: Vec<HopRequire>,
    pub final_tlc_expiry_delta: Option<u64>,
}

#[serde_as]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PaymentRouter {
    pub router_hops: Vec<RouterHop>,
}

#[derive(Debug)]
pub struct AcceptChannelCommand {
    pub temp_channel_id: Hash256,
    pub funding_amount: u128,
    pub shutdown_script: Option<Script>,
    pub max_tlc_value_in_flight: Option<u128>,
    pub max_tlc_number_in_flight: Option<u64>,
    pub min_tlc_value: Option<u128>,
    pub tlc_fee_proportional_millionths: Option<u128>,
    pub tlc_expiry_delta: Option<u64>,
}

/// Response for opening a channel with external funding.
#[derive(Debug, Clone)]
pub struct OpenChannelWithExternalFundingResponse {
    /// The temporary channel ID.
    pub channel_id: Hash256,
    /// The unsigned funding transaction for the user to sign.
    pub unsigned_funding_tx: Transaction,
}

#[cfg(any(debug_assertions, feature = "bench"))]
#[derive(Clone, Debug)]
pub enum DebugEvent {
    // A AddTlc peer message processed with failure
    AddTlcFailed(Pubkey, Hash256, TlcErr),
    // Common event with string
    Common(String),
}

#[macro_export]
macro_rules! debug_event {
    ($network:expr, $debug_event:expr) => {
        #[cfg(any(debug_assertions, feature = "bench"))]
        $network
            .send_message($crate::fiber::network::FiberActorMessage::new_notification(
                $crate::fiber::network::NetworkServiceEvent::DebugEvent(
                    $crate::fiber::network::DebugEvent::Common($debug_event.to_string()),
                ),
            ))
            .expect(ASSUME_NETWORK_ACTOR_ALIVE);
    };
}

#[derive(Clone, Debug, AsRefStr)]
pub enum NetworkServiceEvent {
    NetworkStarted(Pubkey, Vec<MultiAddr>, Vec<Multiaddr>),
    NetworkStopped(Pubkey),
    PeerConnected(Pubkey, Multiaddr),
    PeerDisConnected(Pubkey, Multiaddr),
    // An incoming/outgoing channel is created.
    ChannelCreated(Pubkey, Hash256),
    // An incoming channel is pending to be accepted.
    ChannelPendingToBeAccepted(Pubkey, Hash256),
    // A funding tx is completed. The watch tower may use this to monitor the channel.
    RemoteTxComplete(
        Pubkey,
        Hash256,
        Option<Script>,
        WatchChannelKeys,
        SettlementData,
        ChannelFeatures,
    ),
    // The channel is ready to use (with funding transaction confirmed
    // and both parties sent ChannelReady messages).
    ChannelReady(Pubkey, Hash256, OutPoint),
    // The channel connectivity is online and normal operations may resume.
    ChannelOnline(Pubkey, Hash256, OutPoint),
    // The channel connectivity is offline and normal operations are paused.
    ChannelOffline(Pubkey, Hash256, OutPoint),
    ChannelClosed(Pubkey, Hash256, Byte32),
    ChannelAbandon(Hash256),
    /// An unaccepted inbound channel offer expired from `to_be_accepted_channels`.
    /// Kept separate from `ChannelAbandon` so watchtower consumers never retire an
    /// active channel watch if a peer reuses an existing channel ID as a temporary ID.
    PendingChannelOfferExpired(Hash256),
    ChannelFundingAborted(Hash256),
    // A RevokeAndAck is received from the peer. Other data relevant to this
    // RevokeAndAck message are also assembled here. The watch tower may use this.
    RevokeAndAckReceived(
        Pubkey,  /* Peer pubkey */
        Hash256, /* Channel Id */
        RevocationData,
        SettlementData,
    ),
    // The other party has signed a valid commitment transaction,
    // and we successfully assemble the partial signature from other party
    // to create a complete commitment transaction and a settlement transaction.
    RemoteCommitmentSigned(Pubkey, Hash256, TransactionView, SettlementData),
    // We have signed a valid commitment transaction, and the other party may use
    // the signature we sent to them to create a complete commitment transaction
    LocalCommitmentSigned(Hash256, u64, SettlementData),
    // Preimage is created for the payment hash, the first Hash256 is the payment hash,
    // and the second Hash256 is the preimage.
    PreimageCreated(Hash256, Hash256),
    // Preimage is removed for the payment hash.
    PreimageRemoved(Hash256),
    // Some other debug event for assertion.
    #[cfg(any(debug_assertions, feature = "bench"))]
    DebugEvent(DebugEvent),
}

/// Events owned by the public P2P runtime.
///
/// In-process Fiber messages bypass this type and enter the data plane as
/// [`FiberActorEvent::PeerMessage`].
#[derive(Debug, AsRefStr)]
pub enum PublicNetworkEvent {
    PeerConnected(Pubkey, SessionContext),
    PeerDisconnected(Pubkey, SessionContext),
    /// A Fiber protocol message from a peer. Network ingress messages carry a permit that keeps
    /// their global queue capacity occupied until handling completes; internally injected
    /// messages do not need one.
    FiberMessage(Pubkey, FiberMessage, Option<FiberIngressPermit>),

    // Some gossip messages have been updated in the gossip message store.
    // Normally we need to propagate these messages to the network graph.
    GossipMessageUpdates(GossipMessageUpdates),
    /// A peer completed active historical graph sync. This is a process-lifetime milestone.
    InitialGraphSyncCompleted,
}

/// Events owned by the Fiber channel and payment data plane.
#[derive(Debug, AsRefStr)]
pub enum FiberActorEvent {
    /// A decoded Fiber message from an already authenticated in-process peer.
    PeerMessage(Pubkey, FiberMessage),

    /// Channel related events.
    /// A channel has been accepted.
    /// The two Hash256 are respectively newly agreed channel id and temp channel id,
    /// The two u128 are respectively local and remote funding amount,
    /// and the script is the lock script of the agreed funding cell.
    ChannelAccepted(
        Pubkey,
        Hash256,
        Hash256,
        u128,
        u128,
        Script,
        Option<Script>,
        u64,
        u64,
        u64,
        bool,
    ),
    /// A channel with external funding has been accepted.
    /// This is used when the user wants to sign the funding transaction themselves.
    ChannelAcceptedForExternalFunding {
        peer_id: PeerId,
        new_channel_id: Hash256,
        old_channel_id: Hash256,
        funding_amount: u128,
        remote_funding_amount: u128,
        /// The lock script of the user's wallet, used to collect input cells.
        funding_source_lock_script: Script,
        /// Optional extra deps required by the user's funding lock script.
        funding_source_lock_script_cell_deps: Vec<packed::CellDep>,
        /// The 2-of-2 multisig lock script for the funding cell output.
        funding_cell_lock_script: Script,
        funding_udt_type_script: Option<Script>,
        local_reserved_ckb_amount: u64,
        remote_reserved_ckb_amount: u64,
        funding_fee_rate: u64,
    },
    /// The final unsigned external funding transaction has been negotiated and is ready
    /// for the user to sign without changing its structure.
    ExternalFundingTxReady(Hash256, Transaction),
    /// A channel is ready to use.
    ChannelReady(Hash256, Pubkey, OutPoint),
    /// Retry pending payment attempts for a ChannelReady outpoint after debounce.
    RetryPendingPaymentsForChannel(OutPoint),
    /// A channel is going to be closed, waiting the closing transaction to be broadcasted and confirmed.
    ClosingTransactionPending(Hash256, Pubkey, TransactionView, bool),

    /// Both parties are now able to broadcast a valid funding transaction.
    FundingTransactionPending(Transaction, OutPoint, Hash256),

    /// An externally signed funding transaction was released to the peer. Watch
    /// for confirmation or input double-spends without broadcasting it before signatures are complete.
    ExternalFundingTransactionSubmitted(OutPoint, Hash256, Vec<OutPoint>),

    /// Watch a post-preimage pre-broadcast JIT funding transaction for confirmation
    /// without broadcasting it (e.g. when the receiver has not yet received `TxSignatures`).
    WatchPreBroadcastJitFunding(OutPoint, Hash256),

    /// A funding transaction has been confirmed. The transaction was included in the
    /// block with the given transaction index, and the timestamp in the block header.
    FundingTransactionConfirmed(OutPoint, H256, u32, u64),

    /// A funding transaction has failed.
    FundingTransactionFailed {
        outpoint: OutPoint,
        input_spent: bool,
    },

    /// A closing transaction has been confirmed (pubkey, channel_id, tx_hash, force, close_by_us).
    ClosingTransactionConfirmed(Pubkey, Hash256, Byte32, bool, bool),

    /// A closing transaction has failed (either because of invalid transaction or timeout)
    ClosingTransactionFailed(Pubkey, Hash256, Byte32),

    /// A TLC removal, optionally backed by confirmed on-chain exclusion evidence.
    TlcRemoveReceived(
        PaymentSessionKey,
        Option<u64>,
        RemoveTlcReason,
        Option<(Hash256, TLCId)>,
    ),

    // A payment need to retry
    /// Retry sending a payment (external/immediate trigger).
    RetrySendPayment(PaymentSessionKey, Option<u64>),
    /// Internal timer tick for a parked JIT retry so duplicate timers are suppressed.
    RetrySendPaymentTimer(PaymentSessionKey, Option<u64>),
    /// Restart recovery without duplicating live callback/timer work.
    ResumePaymentAfterClosedChannel(PaymentSessionKey, u64),

    // AddTlc result from peer (payment_hash, attempt_id, add_tlc_result, (previous_channel_id, previous_tlc_id))
    AddTlcResult(
        PaymentSessionKey,
        Option<u64>,
        Result<(Hash256, u64), (ProcessingChannelError, TlcErr)>,
        Option<PrevTlcInfo>,
    ),

    // An owned channel is updated.
    OwnedChannelUpdateEvent(OwnedChannelUpdateEvent),
    /// Retry startup MPP recoveries after a coalesced owned-channel update.
    RetryPendingMppRecoveries,

    // A channel actor stopped event.
    ChannelActorStopped(Hash256, StopReason),

    // A payment actor stopped event.
    PaymentActorStopped(
        PaymentSessionKey,
        ActorId,
        Option<TlcErrPacket>,
        JitFeeProbeState,
    ),
    /// Newly persisted fulfillment can settle upstream before actor exit.
    PaymentSucceeded(PaymentSessionKey),

    // Channel settlement check completed - channel is fully settled on-chain.
    ChannelSettlementCompleted(Hash256),

    // Wake reconciliation when a missing snapshot becomes available, even if settlement
    // was already confirmed. Snapshot recovery alone does not mean settlement is complete.
    ChannelSettlementRecovered(Hash256, ShutdownSettlementRecord),
}

#[derive(Debug)]
pub enum FiberActorMessage {
    Command(FiberActorCommand),
    Event(FiberActorEvent),
    Notification(NetworkServiceEvent),
}

impl FiberActorMessage {
    pub fn new_command(command: FiberActorCommand) -> Self {
        Self::Command(command)
    }

    pub fn new_event(event: FiberActorEvent) -> Self {
        Self::Event(event)
    }

    pub fn new_notification(event: NetworkServiceEvent) -> Self {
        Self::Notification(event)
    }
}

impl Display for FiberActorMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Command(command) => write!(f, "Command.{}", command.as_ref()),
            Self::Event(event) => write!(f, "Event.{}", event.as_ref()),
            Self::Notification(event) => write!(f, "Notification.{}", event.as_ref()),
        }
    }
}

/// Public node mailbox. Public-runtime work and Fiber data-plane work have
/// different envelope variants, so dispatch does not need to classify the
/// command again in `NetworkActor::handle`.
#[derive(Debug)]
pub enum NetworkActorMessage {
    PublicCommand(PublicNetworkCommand),
    PublicEvent(PublicNetworkEvent),
    Fiber(FiberActorMessage),
}

impl NetworkActorMessage {
    pub fn new_command(command: impl Into<Self>) -> Self {
        command.into()
    }

    pub fn new_event(event: impl Into<Self>) -> Self {
        event.into()
    }

    pub fn new_notification(event: NetworkServiceEvent) -> Self {
        Self::Fiber(FiberActorMessage::new_notification(event))
    }
}

impl From<FiberActorMessage> for NetworkActorMessage {
    fn from(message: FiberActorMessage) -> Self {
        Self::Fiber(message)
    }
}

impl From<FiberActorCommand> for NetworkActorMessage {
    fn from(command: FiberActorCommand) -> Self {
        Self::Fiber(FiberActorMessage::new_command(command))
    }
}

impl From<PublicNetworkCommand> for NetworkActorMessage {
    fn from(command: PublicNetworkCommand) -> Self {
        Self::PublicCommand(command)
    }
}

impl From<FiberActorEvent> for NetworkActorMessage {
    fn from(event: FiberActorEvent) -> Self {
        Self::Fiber(FiberActorMessage::new_event(event))
    }
}

impl From<PublicNetworkEvent> for NetworkActorMessage {
    fn from(event: PublicNetworkEvent) -> Self {
        Self::PublicEvent(event)
    }
}

impl TryFrom<NetworkActorMessage> for FiberActorMessage {
    type Error = NetworkActorMessage;

    fn try_from(message: NetworkActorMessage) -> Result<Self, Self::Error> {
        match message {
            NetworkActorMessage::Fiber(message) => Ok(message),
            message => Err(message),
        }
    }
}

impl TryFrom<NetworkActorMessage> for PublicNetworkCommand {
    type Error = NetworkActorMessage;

    fn try_from(message: NetworkActorMessage) -> Result<Self, Self::Error> {
        match message {
            NetworkActorMessage::PublicCommand(command) => Ok(command),
            message => Err(message),
        }
    }
}

impl Display for NetworkActorMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PublicCommand(command) => write!(f, "PublicCommand.{}", command.as_ref()),
            Self::PublicEvent(event) => write!(f, "PublicEvent.{}", event.as_ref()),
            Self::Fiber(message) => message.fmt(f),
        }
    }
}

/// Restricted handle accepted by the Fiber channel/payment data plane.
#[derive(Clone, Debug)]
pub struct FiberActorRef {
    actor: DerivedActorRef<FiberActorMessage>,
    public_network: Option<DerivedActorRef<PublicNetworkCommand>>,
}

impl FiberActorRef {
    pub fn from_network(actor: &ActorRef<NetworkActorMessage>) -> Self {
        Self {
            actor: actor.get_derived(),
            public_network: Some(actor.get_derived()),
        }
    }

    pub fn from_fiber(actor: &ActorRef<FiberActorMessage>) -> Self {
        Self {
            actor: actor.get_derived(),
            public_network: None,
        }
    }

    /// Sends work through the public P2P runtime when this data plane is
    /// attached to one. Hosted tenants deliberately have no such capability.
    pub fn send_public_command(&self, command: PublicNetworkCommand) -> Result<(), String> {
        let actor = self
            .public_network
            .as_ref()
            .ok_or_else(|| "public network service is unavailable".to_string())?;
        actor
            .send_message(command)
            .map_err(|error| error.to_string())
    }

    fn send_public_after(
        &self,
        delay: Duration,
        command: impl FnOnce() -> PublicNetworkCommand + Send + 'static,
    ) {
        if let Some(actor) = self.public_network.as_ref() {
            actor.send_after(delay, command);
        }
    }
}

impl std::ops::Deref for FiberActorRef {
    type Target = DerivedActorRef<FiberActorMessage>;

    fn deref(&self) -> &Self::Target {
        &self.actor
    }
}

impl PartialEq for FiberActorRef {
    fn eq(&self, other: &Self) -> bool {
        self.actor.get_cell() == other.actor.get_cell()
    }
}

impl Eq for FiberActorRef {}

#[derive(Debug, Clone)]
pub struct FiberMessageWithTarget {
    pub target: Pubkey,
    pub message: FiberMessage,
}

impl FiberMessageWithTarget {
    pub fn new(target: Pubkey, message: FiberMessage) -> Self {
        Self { target, message }
    }
}

#[derive(Debug)]
pub struct GossipMessageWithTarget {
    pub target: Pubkey,
    pub message: GossipMessage,
}

impl GossipMessageWithTarget {
    pub fn new(target: Pubkey, message: GossipMessage) -> Self {
        Self { target, message }
    }
}

#[derive(Clone, Default)]
pub(crate) struct ShutdownSettlementCheckTracker {
    in_flight: Arc<StdMutex<HashSet<Hash256>>>,
    cursors: Arc<StdMutex<HashMap<Hash256, crate::ckb::settlement::SettlementWalkCursor>>>,
}

pub(crate) struct ShutdownSettlementInFlightGuard {
    in_flight: Arc<StdMutex<HashSet<Hash256>>>,
    channel_id: Hash256,
}

impl Drop for ShutdownSettlementInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&self.channel_id);
    }
}

impl ShutdownSettlementCheckTracker {
    pub(crate) fn try_acquire(
        &self,
        channel_id: Hash256,
    ) -> Option<ShutdownSettlementInFlightGuard> {
        let mut guard = self
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.insert(channel_id) {
            Some(ShutdownSettlementInFlightGuard {
                in_flight: Arc::clone(&self.in_flight),
                channel_id,
            })
        } else {
            None
        }
    }

    pub(crate) fn get_cursor(
        &self,
        channel_id: &Hash256,
    ) -> Option<crate::ckb::settlement::SettlementWalkCursor> {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(channel_id)
            .cloned()
    }

    pub(crate) fn set_cursor(
        &self,
        channel_id: Hash256,
        cursor: Option<crate::ckb::settlement::SettlementWalkCursor>,
    ) {
        let mut guard = self
            .cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match cursor {
            Some(cursor) => {
                guard.insert(channel_id, cursor);
            }
            None => {
                guard.remove(&channel_id);
            }
        }
    }

    pub(crate) fn remove_cursor(&self, channel_id: &Hash256) {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(channel_id);
    }

    pub(crate) fn retain_cursors(&self, active_channels: &HashSet<Hash256>) {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|channel_id, _| active_channels.contains(channel_id));
    }
}

/// Shared Fiber channel/payment data plane.
///
/// This core deliberately has no P2P actor identity of its own. Both
/// the public `NetworkActor` and a local-only `HostedTenantActor` drive it with
/// their respective runtime state.
pub(crate) struct FiberActorCore<S, C> {
    signing_events: crate::signing::ChannelSigningEvents,
    // An event emitter to notify outside observers.
    event_sender: mpsc::Sender<NetworkServiceEvent>,
    chain_actor: ActorRef<CkbChainMessage>,
    store: S,
    store_actor: Option<ActorRef<StoreActorMessage>>,
    network_graph: Arc<RwLock<NetworkGraph<S>>>,
    chain_client: C,
    shutdown_settlement_tracker: ShutdownSettlementCheckTracker,
}

struct PublicNetworkRuntimeState {
    state_to_be_persisted: PersistentNetworkActorState,
    node_name: Option<AnnouncedNodeName>,
    announced_addrs: Vec<Multiaddr>,
    auto_announce: bool,
    last_node_announcement_message: Option<NodeAnnouncement>,
    control: ServiceAsyncControl,
    peer_message_policy: Arc<StdMutex<PeerMessagePolicy>>,
    #[cfg(not(target_arch = "wasm32"))]
    onion_service_token: Option<tokio_util::sync::CancellationToken>,
    peer_session_map: HashMap<Pubkey, ConnectedPeer>,
    pending_save_peer_addresses: HashMap<PeerId, Vec<Multiaddr>>,
    gossip_actor: Option<ActorRef<GossipActorMessage>>,
    /// None if graph sync is disabled; once true, it stays true until this process exits.
    synced_to_graph: Option<bool>,
    max_inbound_peers: usize,
    min_outbound_peers: usize,
    enable_peer_reconnect_backoff: bool,
    peer_reconnect_backoff_attempts: HashMap<Pubkey, u32>,
    requested_disconnect_peers: HashSet<Pubkey>,
}

struct FiberActorStateArgs {
    private_key: Privkey,
    entropy: [u8; 32],
    default_shutdown_script: Script,
    network: FiberActorRef,
    peer_channel_index: PeerChannelIndex,
    features: FeatureVector,
}

type BoxedFiberFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

impl<S, C> FiberActorCore<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    pub fn new(
        event_sender: mpsc::Sender<NetworkServiceEvent>,
        chain_actor: ActorRef<CkbChainMessage>,
        store: S,
        store_actor: Option<ActorRef<StoreActorMessage>>,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
        chain_client: C,
    ) -> Self {
        Self {
            signing_events: Default::default(),
            event_sender,
            chain_actor,
            store: store.clone(),
            store_actor,
            network_graph,
            chain_client,
            shutdown_settlement_tracker: ShutdownSettlementCheckTracker::default(),
        }
    }

    #[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
    fn with_signing_events(mut self, events: crate::signing::ChannelSigningEvents) -> Self {
        self.signing_events = events;
        self
    }

    fn build_actor_state(
        &self,
        config: &FiberConfig,
        args: FiberActorStateArgs,
    ) -> FiberActorState<S, C> {
        let FiberActorStateArgs {
            private_key,
            entropy,
            default_shutdown_script,
            network,
            peer_channel_index,
            features,
        } = args;
        FiberActorState {
            signing_events: self.signing_events.clone(),
            store: self.store.clone(),
            currency: config.currency(),
            store_actor: self.store_actor.clone(),
            private_key,
            entropy,
            default_shutdown_script,
            network,
            p2p_peers: Default::default(),
            p2p_peer_features: Default::default(),
            p2p_peer_ips: Default::default(),
            in_process_peers: Default::default(),
            peer_channel_index,
            channels: Default::default(),
            channels_funding_lock_script_cache: Default::default(),
            outpoint_channel_map: Default::default(),
            to_be_accepted_channels: ToBeAcceptedChannels::new_with_config(config),
            orphaned_inbound_offers: Default::default(),
            pending_channels: Default::default(),
            chain_actor: self.chain_actor.clone(),
            chain_client: self.chain_client.clone(),
            open_channel_auto_accept_min_ckb_funding_amount: config
                .open_channel_auto_accept_min_ckb_funding_amount(),
            auto_accept_channel_ckb_funding_amount: config.auto_accept_channel_ckb_funding_amount(),
            pending_channels_number_limit: config
                .pending_channels_number_limit
                .unwrap_or(DEFAULT_PENDING_CHANNELS_NUMBER_LIMIT),
            tlc_expiry_delta: config.tlc_expiry_delta(),
            tlc_min_value: config.tlc_min_value(),
            tlc_fee_proportional_millionths: config.tlc_fee_proportional_millionths(),
            features,
            channel_ephemeral_config: ChannelEphemeralConfig {
                funding_timeout_seconds: config.funding_timeout_seconds,
                external_funding_timeout_seconds: config.external_funding_timeout_seconds,
                external_funding: Default::default(),
                is_internal_channel: false,
                paused_ack_peer_response_wait_ms: 0,
                paused_close_peer_response_wait_ms: 0,
                sponsor_remote_reserve_max_ckb: None,
                pre_broadcast_jit: false,
                require_zero_remote_funding: false,
                jit_setup_phase_timeouts: false,
                accept_jit_reserve_carve_out: false,
                jit_open_fee_credit: 0,
            },
            inflight_payments: Default::default(),
            pending_mpp_recoveries: Default::default(),
            pending_closed_add_mpp_recoveries: Default::default(),
            last_mpp_recovery_scan: None,
            mpp_recovery_trailing_scheduled: false,
            pending_trampoline_settlements: Default::default(),
            pending_tenant_opening_replies: HashMap::new(),
            pending_external_funding_replies: self
                .store
                .list_tenant_channel_openings()
                .into_iter()
                .filter(|opening| !opening.terminated && opening.result.is_none())
                .map(|opening| {
                    let (sender, _receiver) = tokio::sync::oneshot::channel();
                    (opening.channel_id, sender.into())
                })
                .collect(),
            last_channel_ready_scan: Default::default(),
            pending_channel_ready_retry_scans: Default::default(),
            pending_remove_tlcs: Default::default(),
            inflight_tracers: Default::default(),
            published_channel_closed: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            delivery_port: None,
            #[cfg(not(target_arch = "wasm32"))]
            deferred_hosted_trampoline_settlements: Default::default(),
            #[cfg(not(target_arch = "wasm32"))]
            hosted_activity_epoch: 0,
            #[cfg(test)]
            test_state: Default::default(),
            jit: {
                let jit_config = if config.jit.udts.is_empty() {
                    config.jit_channel_config()
                } else {
                    config.jit_channel_config_with_whitelist(&get_udt_whitelist())
                };
                JitSession::new(jit_config)
            },
            jit_retry_delay_ms: Default::default(),
            jit_retry_armed: Default::default(),
            jit_fee_probe_states: Default::default(),
            jit_offline_hold_timers: Default::default(),
            trampoline_probe_failures: Default::default(),
            jit_rejection_probe_failures: Default::default(),
        }
    }

    /// Start Tor onion hidden service if properly configured.
    /// Returns the onion multiaddr and a CancellationToken to stop the service,
    /// or None if the required configuration (onion_server or proxy_url) is missing.
    #[cfg(not(target_arch = "wasm32"))]
    async fn start_onion_service(
        &self,
        config: &FiberConfig,
        listening_addrs: &[MultiAddr],
        my_peer_id: &tentacle::secio::PeerId,
        tracker: &tokio_util::task::TaskTracker,
        myself: ActorRef<NetworkActorMessage>,
    ) -> Result<Option<(MultiAddr, tokio_util::sync::CancellationToken)>, String> {
        use std::{
            net::{Ipv4Addr, SocketAddr},
            time::Duration,
        };

        use tokio::time::timeout;

        // Resolve p2p listen address for onion service forwarding
        let p2p_listen_address: SocketAddr = match &config.onion.p2p_listen_address {
            Some(addr) => {
                let addr: SocketAddr = addr
                    .parse()
                    .map_err(|err| format!("Failed to parse onion_p2p_listen_address: {}", err))?;
                if addr.port() == 0 {
                    return Err("onion_p2p_listen_address port must not be 0".to_string());
                }
                addr
            }
            None => {
                // Try to derive from listening addresses
                let port = listening_addrs.iter().find_map(|addr| {
                    let mut iter = addr.iter();
                    if let (
                        Some(tentacle::multiaddr::Protocol::Ip4(ip)),
                        Some(tentacle::multiaddr::Protocol::Tcp(port)),
                    ) = (iter.next(), iter.next())
                    {
                        if ip == Ipv4Addr::new(0, 0, 0, 0) || ip == Ipv4Addr::new(127, 0, 0, 1) {
                            return Some(port);
                        }
                    }
                    None
                });
                match port {
                    Some(port) => {
                        SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1)), port)
                    }
                    None => {
                        error!(
                            "No suitable IPv4 listen address found for onion service; \
                            please configure `onion.p2p_listen_address` or ensure an IPv4 \
                            listener on 0.0.0.0 or 127.0.0.1 is present"
                        );
                        return Err(
                            "No suitable IPv4 listen address found for onion service".to_string()
                        );
                    }
                }
            }
        };

        // Check tor controller is reachable
        let tor_controller_str = config.onion.tor_controller.as_str();
        let tor_controller_addr: SocketAddr = tor_controller_str
            .parse()
            .map_err(|err| format!("Failed to parse tor_controller address: {}", err))?;
        let tor_connect_result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            tokio::net::TcpStream::connect(tor_controller_addr),
        )
        .await;
        match tor_connect_result {
            Ok(Ok(_)) => {
                info!(
                    "Confirmed tor_controller is listening on {}",
                    tor_controller_str
                );
            }
            Ok(Err(_)) | Err(_) => {
                error!(
                    "tor_controller is not listening on {}, skipping onion service",
                    tor_controller_addr
                );
                return Ok(None);
            }
        }

        let onion_private_key_path =
            config
                .onion
                .onion_private_key_path
                .clone()
                .unwrap_or_else(|| {
                    config
                        .base_dir()
                        .join("onion_private_key")
                        .display()
                        .to_string()
                });

        let onion_config = super::onion_service::OnionServiceConfig {
            onion_private_key_path,
            tor_controller: tor_controller_str.to_string(),
            tor_password: config.onion.tor_password.clone(),
            p2p_listen_address,
            onion_external_port: config.onion.onion_external_port,
        };

        let peer_id_str = my_peer_id.to_base58();
        let (onion_service, onion_addr) =
            super::onion_service::OnionService::new(onion_config, &peer_id_str)?;

        let cancel_token = tokio_util::sync::CancellationToken::new();
        let token_clone = cancel_token.clone();
        let (reconnect_tx, mut reconnect_rx) = tokio::sync::mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

        tracker.spawn(async move {
            if let Err(err) = onion_service
                .start(token_clone, reconnect_tx, ready_tx)
                .await
            {
                error!("Onion service stopped with error: {}", err);
            }
        });

        // Wait for the onion service to successfully register with Tor before
        // returning the address, so callers don't advertise an unreachable address.
        match timeout(
            Duration::from_secs(config.onion.onion_service_start_timeout as u64),
            ready_rx,
        )
        .await
        {
            Err(_) => {
                cancel_token.cancel();
                return Err(String::from("Timed out waiting for onion service"));
            }
            Ok(Ok(Ok(()))) => {}
            Ok(Ok(Err(err))) => {
                cancel_token.cancel();
                return Err(err);
            }
            Ok(Err(_)) => {
                cancel_token.cancel();
                return Err("Onion service task exited before signaling readiness".to_string());
            }
        }

        // Listen for Tor reconnection events and trigger peer reconnection
        let cancel_for_listener = cancel_token.clone();
        tracker.spawn(async move {
            loop {
                tokio::select! {
                    msg = reconnect_rx.recv() => {
                        if msg.is_none() {
                            break;
                        }
                        info!("Tor reconnected, delaying before MaintainConnections to let DisconnectPeer events drain");
                        // Delay to ensure that PeerDisconnected events (triggered
                        // by the old Tor connection dropping) are processed by the
                        // actor before we send MaintainConnections. Without this,
                        // MaintainConnections may see stale peer_session_map entries
                        // and skip reconnection, leaving peers disconnected until
                        // the next periodic cycle (1200 s).
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        info!("Triggering MaintainConnections after Tor reconnect");
                        let _ = myself.send_message(NetworkActorMessage::new_command(
                            PublicNetworkCommand::MaintainConnections,
                        ));
                    }
                    _ = cancel_for_listener.cancelled() => {
                        break;
                    }
                }
            }
        });

        Ok(Some((onion_addr, cancel_token)))
    }

    async fn handle_peer_message(
        &self,
        #[cfg_attr(not(any(debug_assertions, feature = "bench")), allow(unused_variables))]
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        peer_pubkey: Pubkey,
        message: FiberMessage,
    ) -> crate::Result<FiberMessageDisposition> {
        match message {
            FiberMessage::Init(_) => {
                return Err(Error::InvalidPeerMessage("unexpected Init".to_string()));
            }
            FiberMessage::JitChannelRegister(register) => {
                let asset = register.funding_udt_type_script.clone();
                if state.on_jit_channel_register(peer_pubkey, JitRegistration::from(register)) {
                    let network_graph = self.network_graph.clone();
                    state
                        .wake_offline_jit_holds_for_asset(&myself, peer_pubkey, &asset)
                        .await;
                    state
                        .resume_waiting_jit_payments(&myself, peer_pubkey, network_graph)
                        .await;
                }
            }
            // We should process OpenChannel message here because there is no channel corresponding
            // to the channel id in the message yet.
            FiberMessage::ChannelInitializationV2(open_channel) => {
                state.check_feature_compatibility(&peer_pubkey)?;
                if open_channel.channel_features != 1 {
                    return Err(ProcessingChannelError::InvalidParameter(
                        "OpenChannelV2 requires features=1".to_owned(),
                    )
                    .into());
                }
                let temp_channel_id = open_channel.channel_id;
                let peer_pubkey_for_logging = peer_pubkey;
                match state
                    .on_open_channel_msg(peer_pubkey, open_channel.clone())
                    .await
                {
                    Ok(()) => {
                        match state.classify_jit_open(peer_pubkey_for_logging, &open_channel) {
                            JitInboundOpen::Abort(reason) => {
                                state.abort_pending_open(
                                    peer_pubkey_for_logging,
                                    temp_channel_id,
                                    reason,
                                );
                            }
                            JitInboundOpen::Accept => {
                                let udt = open_channel.funding_udt_type_script.clone();
                                match reserved_capacity(&state.default_shutdown_script, &udt) {
                                    Ok(reserved) => {
                                        let funding_amount = if udt.is_some() {
                                            0
                                        } else {
                                            reserved.as_u64() as u128
                                        };
                                        let accept_channel = AcceptChannelCommand {
                                            temp_channel_id,
                                            funding_amount,
                                            shutdown_script: None,
                                            max_tlc_number_in_flight: None,
                                            max_tlc_value_in_flight: None,
                                            min_tlc_value: None,
                                            tlc_fee_proportional_millionths: None,
                                            tlc_expiry_delta: None,
                                        };
                                        let jit_open_fee_credit = if udt.is_none()
                                            && state.jit.lsp_receiver_pays_open_fee(&None)
                                        {
                                            u64::try_from(
                                                state.jit.lsp_open_fee(&None).unwrap_or(0),
                                            )
                                            .unwrap_or(u64::MAX)
                                        } else {
                                            0
                                        };
                                        match Box::pin(
                                            state.create_inbound_channel_with_jit_carve_out(
                                                accept_channel,
                                                open_channel.is_jit_reserve_carve_out(),
                                                jit_open_fee_credit,
                                            ),
                                        )
                                        .await
                                        {
                                            Ok(_) => {}
                                            Err(
                                                err @ ProcessingChannelError::InvalidParameter(_),
                                            ) => {
                                                warn!(
                                                    peer = format!("{peer_pubkey_for_logging:?}"),
                                                    channel_id = ?temp_channel_id,
                                                    %err,
                                                    "Aborting invalid JIT open channel"
                                                );
                                                state.abort_pending_open(
                                                    peer_pubkey_for_logging,
                                                    temp_channel_id,
                                                    &err.to_string(),
                                                );
                                            }
                                            Err(err) => return Err(err.into()),
                                        }
                                    }
                                    Err(err) => {
                                        error!(
                                            peer = format!("{peer_pubkey_for_logging:?}"),
                                            %err,
                                            "Failed to compute reserve-only funding for JIT channel accept"
                                        );
                                        state.abort_pending_open(
                                            peer_pubkey_for_logging,
                                            temp_channel_id,
                                            "failed to compute JIT reserved capacity",
                                        );
                                    }
                                }
                            }
                            JitInboundOpen::Pass => {
                                let auto_accept =
                                    state.will_auto_accept_open_channel(&open_channel);
                                if auto_accept {
                                    let accept_channel = AcceptChannelCommand {
                                        temp_channel_id,
                                        funding_amount: state
                                            .auto_accept_funding_amount(&open_channel),
                                        shutdown_script: None,
                                        max_tlc_number_in_flight: None,
                                        max_tlc_value_in_flight: None,
                                        min_tlc_value: None,
                                        tlc_fee_proportional_millionths: None,
                                        tlc_expiry_delta: None,
                                    };
                                    match Box::pin(state.create_inbound_channel(accept_channel))
                                        .await
                                    {
                                        Ok(_) => {}
                                        Err(err) => {
                                            // Defense-in-depth: an auto-accept offer bypassed
                                            // `unaccepted_channel_global_limit` on admission. If
                                            // auto-accept still fails, ensure the offer cannot remain
                                            // above `unaccepted_channel_global_limit`.
                                            if state.to_be_accepted_channels.map.len()
                                                > state.unaccepted_channel_global_limit()
                                                && state
                                                    .to_be_accepted_channels
                                                    .remove(&temp_channel_id)
                                                    .is_some()
                                            {
                                                state
                                                    .store
                                                    .delete_channel_open_record(&temp_channel_id);
                                                state
                                                    .orphaned_inbound_offers
                                                    .remove(&temp_channel_id);
                                                let _ = state.network.send_message(
                                                    FiberActorMessage::new_notification(
                                                        NetworkServiceEvent::PendingChannelOfferExpired(
                                                            temp_channel_id,
                                                        ),
                                                    ),
                                                );
                                            }
                                            match err {
                                                ProcessingChannelError::InvalidParameter(_) => {
                                                    warn!(
                                                        "Failed to auto-accept channel {:?} from peer {:?}: {}",
                                                        temp_channel_id, peer_pubkey_for_logging, err
                                                    );
                                                    debug_event!(myself, "ChannelAutoAcceptFailed");
                                                }
                                                err => return Err(err.into()),
                                            }
                                        }
                                    }
                                } else {
                                    // Log warning when auto-accept fails
                                    state.log_receiver_auto_accept_failure(
                                        &peer_pubkey_for_logging,
                                        &open_channel,
                                        temp_channel_id,
                                    );
                                    debug_event!(myself, "ChannelAutoAcceptFailed");
                                }
                            }
                        }
                    }
                    Err(err) => {
                        error!("Failed to process OpenChannel message: {}", err);
                        if state.network.public_network.is_none() {
                            // End the initiator's opening using the existing protocol. Do
                            // not leave T waiting on an offer the tenant will never accept.
                            state
                                .send_fiber_message(
                                    &peer_pubkey,
                                    FiberMessage::ChannelNormalOperation(
                                        FiberChannelMessage::TxAbort(TxAbort {
                                            channel_id: temp_channel_id,
                                            message:
                                                b"hosted tenants do not accept inbound channels"
                                                    .to_vec(),
                                        }),
                                    ),
                                )
                                .await?;
                        }
                    }
                }
            }
            FiberMessage::ChannelNormalOperation(msg) => {
                state.check_feature_compatibility(&peer_pubkey)?;
                let channel_id = msg.get_channel_id();
                let mut found = state
                    .peer_channel_index
                    .has_channel(&peer_pubkey, &channel_id);

                // If a channel message arrives before the live actor has processed the reconnect,
                // attempt to nudge reestablishment on-the-fly so the message is not dropped.
                if !found && state.is_peer_available(&peer_pubkey) {
                    if let Some(actor_state) = state.store.get_channel_actor_state(&channel_id) {
                        let _peer_id =
                            PeerId::from_public_key(&super::types::pubkey_to_tentacle(peer_pubkey));
                        if !actor_state.is_closed()
                            && actor_state.get_remote_pubkey() == peer_pubkey
                        {
                            let channel_ready = state.channels.contains_key(&channel_id)
                                || state.reestablish_channel(channel_id).await.is_ok();
                            if channel_ready {
                                found = true;
                            }
                        }
                    }
                }

                if !found {
                    debug!(
                        peer = format!("{peer_pubkey:?}"),
                        channel = format!("{channel_id:?}"),
                        "Dropping peer message for a channel not associated with the peer"
                    );
                    return Ok(FiberMessageDisposition::UnknownChannel);
                }
                state
                    .send_message_to_channel_actor(
                        channel_id,
                        Some(peer_pubkey),
                        ChannelActorMessage::PeerMessage(msg),
                    )
                    .await;
            }
        };
        Ok(FiberMessageDisposition::Processed)
    }

    fn handle_event<'a>(
        &'a self,
        myself: FiberActorRef,
        state: &'a mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> BoxedFiberFuture<'a, crate::Result<()>> {
        match event {
            FiberActorEvent::PeerMessage(pubkey, message) => Box::pin(async move {
                self.handle_peer_message(myself, state, pubkey, message)
                    .await?;
                Ok(())
            }),
            event @ (FiberActorEvent::ChannelReady(..)
            | FiberActorEvent::ChannelActorStopped(..)
            | FiberActorEvent::ChannelSettlementCompleted(..)
            | FiberActorEvent::ChannelSettlementRecovered(..)) => {
                Box::pin(self.handle_channel_lifecycle_event(myself, state, event))
            }
            event @ (FiberActorEvent::FundingTransactionPending(..)
            | FiberActorEvent::ExternalFundingTransactionSubmitted(..)
            | FiberActorEvent::WatchPreBroadcastJitFunding(..)
            | FiberActorEvent::FundingTransactionConfirmed(..)
            | FiberActorEvent::FundingTransactionFailed { .. }
            | FiberActorEvent::ClosingTransactionPending(..)
            | FiberActorEvent::ClosingTransactionConfirmed(..)) => {
                Box::pin(Self::handle_funding_and_closing_event(state, event))
            }
            event @ FiberActorEvent::TlcRemoveReceived(..) => {
                Box::pin(self.handle_tlc_remove_received_event(myself, state, event))
            }
            event @ (FiberActorEvent::ResumePaymentAfterClosedChannel(..)
            | FiberActorEvent::RetrySendPayment(..)
            | FiberActorEvent::RetrySendPaymentTimer(..)
            | FiberActorEvent::AddTlcResult(..)
            | FiberActorEvent::OwnedChannelUpdateEvent(..)
            | FiberActorEvent::RetryPendingMppRecoveries
            | FiberActorEvent::PaymentSucceeded(..)
            | FiberActorEvent::PaymentActorStopped(..)) => {
                Box::pin(self.handle_payment_and_graph_event(myself, state, event))
            }
            event @ FiberActorEvent::ChannelAcceptedForExternalFunding { .. } => {
                Box::pin(Self::handle_external_funding_accepted_event(state, event))
            }
            event => Box::pin(std::future::ready(
                self.handle_sync_event(myself, state, event),
            )),
        }
    }

    fn handle_sync_event(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> crate::Result<()> {
        match event {
            FiberActorEvent::ChannelAccepted(
                pubkey,
                new,
                old,
                local,
                remote,
                script,
                udt_funding_script,
                local_reserved_ckb_amount,
                remote_reserved_ckb_amount,
                funding_fee_rate,
                sponsor_remote_reserve,
            ) => {
                assert_ne!(new, old, "new and old channel id must be different");
                if let Some(channel) = state.channels.remove(&old) {
                    debug!("Channel accepted: {:?} -> {:?}", old, new);
                    state.channels.insert(new, channel);
                    state.peer_channel_index.replace_channel(pubkey, old, new);
                    state.replace_jit_open_channel_id(old, new, remote_reserved_ckb_amount);
                    if state.jit.reconcile_sponsored_open(
                        new,
                        sponsor_remote_reserve.then_some(remote_reserved_ckb_amount),
                    ) {
                        state.persist_jit();
                    }

                    state.move_channel_open_record_to_final_id(&old, new);

                    debug!("Starting funding channel");
                    // TODO: Here we implies the one who receives AcceptChannel message
                    //  (i.e. the channel initiator) will send TxUpdate message first.
                    myself
                        .send_message(FiberActorMessage::new_command(
                            FiberActorCommand::UpdateChannelFunding(
                                new,
                                Default::default(),
                                FundingRequest {
                                    script,
                                    udt_type_script: udt_funding_script,
                                    local_amount: local,
                                    funding_fee_rate,
                                    remote_amount: remote,
                                    local_reserved_ckb_amount,
                                    remote_reserved_ckb_amount,
                                    sponsor_remote_reserve,
                                },
                            ),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
            }
            FiberActorEvent::ClosingTransactionFailed(pubkey, channel_id, tx_hash) => {
                state.inflight_tracers.remove(&tx_hash.clone().into());
                error!(
                    "Closing transaction failed for channel {:?}, tx hash: {:?}, peer pubkey: {:?}",
                    &channel_id, &tx_hash, &pubkey
                );
            }
            FiberActorEvent::RetryPendingPaymentsForChannel(channel_outpoint) => {
                if state
                    .pending_channel_ready_retry_scans
                    .remove(&channel_outpoint)
                    && state.outpoint_channel_map.contains_key(&channel_outpoint)
                {
                    state
                        .last_channel_ready_scan
                        .insert(channel_outpoint.clone(), now_timestamp_as_millis_u64());
                    state.retry_pending_payments_for_channel(&myself, &channel_outpoint);
                }
            }
            FiberActorEvent::ExternalFundingTxReady(channel_id, funding_tx) => {
                if let Some(mut opening) = state.store.get_tenant_channel_opening(&channel_id) {
                    if opening.result.is_none() {
                        if let Some(channel) = state.store.get_channel_actor_state(&channel_id) {
                            match channel.tenant_opening_result(funding_tx.clone()) {
                                Ok(result) => {
                                    opening.result = Some(result.clone());
                                    state.store.put_tenant_channel_opening(opening);
                                    state.reply_tenant_opening(channel_id, Ok(result));
                                }
                                Err(err) => {
                                    state.reply_tenant_opening(channel_id, Err(err));
                                }
                            }
                        }
                    }
                }

                if let Some(reply) = state.pending_external_funding_replies.remove(&channel_id) {
                    debug!(
                        "Returning negotiated unsigned external funding tx for channel {:?}: {:?}",
                        channel_id,
                        funding_tx.calc_tx_hash()
                    );
                    let _ = reply.send(Ok(OpenChannelWithExternalFundingResponse {
                        channel_id,
                        unsigned_funding_tx: funding_tx,
                    }));
                } else {
                    warn!(
                        "No pending external funding reply found when tx became ready for channel {:?}",
                        channel_id
                    );
                }
            }
            _ => unreachable!("unexpected sync fiber actor event"),
        }
        Ok(())
    }

    async fn retry_pending_mpp_recoveries(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
    ) {
        state.pending_mpp_recoveries.retain(|key| {
            self.store
                .get_payment_session(*key)
                .is_some_and(|session| can_recover_failed_mpp_part(&session, &self.store))
        });
        for key in state
            .pending_mpp_recoveries
            .iter()
            .copied()
            .collect::<Vec<_>>()
        {
            Box::pin(self.resume_payment_actor_and_send_command(
                myself.clone(),
                state,
                key,
                PaymentActorMessage::RecoverFailedMpp(None),
            ))
            .await;
        }
    }

    async fn handle_payment_and_graph_event(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> crate::Result<()> {
        match event {
            FiberActorEvent::ResumePaymentAfterClosedChannel(session_key, attempt_id) => {
                Box::pin(self.resume_payment_actor_and_send_command(
                    myself,
                    state,
                    session_key,
                    PaymentActorMessage::ResumeAfterClosedChannel(attempt_id),
                ))
                .await;
            }
            FiberActorEvent::RetrySendPayment(session_key, attempt_id) => {
                self.handle_retry_send_payment(myself, state, session_key, attempt_id, false)
                    .await;
            }
            FiberActorEvent::RetrySendPaymentTimer(session_key, attempt_id) => {
                self.handle_retry_send_payment(myself, state, session_key, attempt_id, true)
                    .await;
            }
            FiberActorEvent::AddTlcResult(
                session_key,
                attempt_id,
                add_tlc_result,
                previous_tlc,
            ) => {
                Box::pin(self.on_add_tlc_result_event(
                    myself,
                    state,
                    session_key,
                    attempt_id,
                    add_tlc_result,
                    previous_tlc,
                ))
                .await;
            }
            FiberActorEvent::OwnedChannelUpdateEvent(owned_channel_update_event) => {
                let mut graph_write_guard = self.network_graph.write().await;
                debug!(
                    "Received owned channel update event: {:?}",
                    owned_channel_update_event
                );
                let is_down =
                    matches!(owned_channel_update_event, OwnedChannelUpdateEvent::Down(_));
                let is_up = matches!(owned_channel_update_event, OwnedChannelUpdateEvent::Up(_));
                let up_outpoint = match &owned_channel_update_event {
                    OwnedChannelUpdateEvent::Up(info) => Some(info.channel_outpoint.clone()),
                    _ => None,
                };
                graph_write_guard.process_owned_channel_update_event(owned_channel_update_event);
                drop(graph_write_guard);
                if is_down {
                    debug!("Owned channel is down");
                }
                if let Some(outpoint) = up_outpoint {
                    state.wake_existing_channel_waits(&myself, &outpoint);
                }
                if is_up && !state.pending_mpp_recoveries.is_empty() {
                    match decide_mpp_recovery_scan(
                        &mut state.last_mpp_recovery_scan,
                        &mut state.mpp_recovery_trailing_scheduled,
                        now_timestamp_as_millis_u64(),
                    ) {
                        ChannelReadyRetryScanDecision::ScanNow => {
                            Box::pin(self.retry_pending_mpp_recoveries(myself, state)).await;
                        }
                        ChannelReadyRetryScanDecision::ScheduleTrailing(delay) => {
                            myself.send_after(delay, || {
                                FiberActorMessage::new_event(
                                    FiberActorEvent::RetryPendingMppRecoveries,
                                )
                            });
                        }
                        ChannelReadyRetryScanDecision::AlreadyScheduled => {}
                    }
                }
            }
            FiberActorEvent::RetryPendingMppRecoveries => {
                state.mpp_recovery_trailing_scheduled = false;
                state.last_mpp_recovery_scan = Some(now_timestamp_as_millis_u64());
                Box::pin(self.retry_pending_mpp_recoveries(myself, state)).await;
            }
            FiberActorEvent::PaymentSucceeded(session_key) => {
                let payment_hash = session_key.payment_hash;
                let is_public_session = session_key.upstream_tlc_key.is_none();
                let jit_peer = is_public_session
                    .then(|| state.jit.peer_for_payment(payment_hash))
                    .flatten();
                state.pending_mpp_recoveries.remove(&session_key);
                state.pending_closed_add_mpp_recoveries.remove(&session_key);
                state.jit_fee_probe_states.remove(&session_key);
                Box::pin(state.resolve_trampoline_upstream(myself.clone(), session_key, None))
                    .await;
                if is_public_session
                    && state
                        .store
                        .get_payment_session(session_key)
                        .is_some_and(|session| session.status == PaymentStatus::Success)
                {
                    if let Some(peer) = jit_peer {
                        state.jit.clear_open_failure_cooldown(&peer);
                    }
                    state.finish_jit_payment(payment_hash).await;
                    state
                        .drain_jit_pumps(&myself, self.network_graph.clone())
                        .await;
                }
            }
            FiberActorEvent::PaymentActorStopped(
                session_key,
                actor_id,
                last_error_packet,
                probe_state,
            ) => {
                let payment_hash = session_key.payment_hash;
                let is_public_session = session_key.upstream_tlc_key.is_none();
                let was_reserved_jit =
                    is_public_session && state.jit.tracks_open_or_reservation(payment_hash);
                let jit_peer = is_public_session
                    .then(|| state.jit.peer_for_payment(payment_hash))
                    .flatten();
                if state
                    .store
                    .get_payment_session(session_key)
                    .is_none_or(|session| session.status.is_final())
                {
                    state.jit_fee_probe_states.remove(&session_key);
                } else if probe_state.any() {
                    state.jit_fee_probe_states.insert(session_key, probe_state);
                }
                if state.pending_mpp_recoveries.contains(&session_key)
                    && self
                        .store
                        .get_payment_session(session_key)
                        .is_none_or(|session| !can_recover_failed_mpp_part(&session, &self.store))
                {
                    state.pending_mpp_recoveries.remove(&session_key);
                }
                if self
                    .store
                    .get_payment_session(session_key)
                    .is_none_or(|session| session.status.is_final())
                {
                    state.pending_closed_add_mpp_recoveries.remove(&session_key);
                }
                Box::pin(state.on_payment_actor_stopped(
                    myself.clone(),
                    session_key,
                    actor_id,
                    last_error_packet,
                ))
                .await;
                if is_public_session {
                    let session = state.store.get_payment_session(session_key);
                    if !state.inflight_payments.contains_key(&session_key)
                        && session.as_ref().is_none_or(|s| s.status.is_final())
                    {
                        if let Some(peer) = jit_peer {
                            match session.as_ref().map(|s| s.status) {
                                Some(PaymentStatus::Success) => {
                                    state.jit.clear_open_failure_cooldown(&peer);
                                }
                                Some(PaymentStatus::Failed) if was_reserved_jit => {
                                    let bucket =
                                        state.jit.open_ip_bucket(&peer).unwrap_or_else(|| {
                                            IpBucket::from_opt(
                                                state.p2p_peer_ips.get(&peer).copied(),
                                            )
                                        });
                                    state.jit.record_open_failure_for_bucket(
                                        peer,
                                        bucket,
                                        now_timestamp_as_millis_u64(),
                                    );
                                }
                                _ => {}
                            }
                        }
                        let can_finish =
                            if session.as_ref().map(|s| s.status) == Some(PaymentStatus::Failed) {
                                state
                                    .abort_unbroadcast_pre_broadcast_jits_for_payment(payment_hash)
                                    .await
                                    == PreBroadcastAbortOutcome::Aborted
                            } else {
                                true
                            };
                        if can_finish {
                            state.finish_jit_payment(payment_hash).await;
                        }
                        state
                            .drain_jit_pumps(&myself, self.network_graph.clone())
                            .await;
                    }
                }
            }
            _ => unreachable!("unexpected payment or graph event"),
        }
        Ok(())
    }

    async fn handle_channel_lifecycle_event(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> crate::Result<()> {
        match event {
            FiberActorEvent::ChannelReady(channel_id, pubkey, channel_outpoint) => {
                info!(
                    "Channel ({:?}) to peer {:?} is now ready",
                    channel_id, pubkey
                );
                state.peer_channel_index.mark_channel_ready(&channel_id);

                if let Some(mut record) = state.store.get_channel_open_record(&channel_id) {
                    record.update_status(ChannelOpeningStatus::ChannelReady);
                    state.store.insert_channel_open_record(record);
                }

                state
                    .outpoint_channel_map
                    .insert(channel_outpoint.clone(), channel_id);

                myself
                    .send_message(FiberActorMessage::new_notification(
                        NetworkServiceEvent::ChannelReady(
                            pubkey,
                            channel_id,
                            channel_outpoint.clone(),
                        ),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);

                match decide_channel_ready_retry_scan(
                    &mut state.last_channel_ready_scan,
                    &mut state.pending_channel_ready_retry_scans,
                    channel_outpoint.clone(),
                    now_timestamp_as_millis_u64(),
                ) {
                    ChannelReadyRetryScanDecision::ScanNow => {
                        state.retry_pending_payments_for_channel(&myself, &channel_outpoint);
                    }
                    ChannelReadyRetryScanDecision::ScheduleTrailing(delay) => {
                        let ch_outpoint = channel_outpoint.clone();
                        debug!(
                            "Debounced ChannelReady retry scan for {:?}, scheduling deferred scan in {}ms",
                            ch_outpoint,
                            delay.as_millis()
                        );
                        myself.send_after(delay, move || {
                            FiberActorMessage::new_event(
                                FiberActorEvent::RetryPendingPaymentsForChannel(ch_outpoint),
                            )
                        });
                    }
                    ChannelReadyRetryScanDecision::AlreadyScheduled => {
                        trace!(
                            "Debounced ChannelReady retry scan for {:?}, trailing scan already scheduled",
                            channel_outpoint
                        );
                    }
                }

                Box::pin(
                    state.recover_trampoline_settlements_for_channel(myself.clone(), channel_id),
                )
                .await;
                state
                    .retry_jit_waiting_payments(
                        &myself,
                        channel_id,
                        &pubkey,
                        &channel_outpoint,
                        self.network_graph.clone(),
                    )
                    .await;

                debug_event!(
                    myself,
                    format!(
                        "Channel is now ready with channel_id {:?} to peer {:?}",
                        channel_id, pubkey
                    )
                );
            }
            FiberActorEvent::ChannelActorStopped(channel_id, reason) => {
                if matches!(
                    reason,
                    StopReason::Abandon
                        | StopReason::AbortFunding
                        | StopReason::AbortFundingWithDetail(_)
                ) {
                    if let Some(mut opening) = state.store.get_tenant_channel_opening(&channel_id) {
                        opening.terminated = true;
                        state.store.put_tenant_channel_opening(opening);
                    }
                }

                if let Some(mut record) = state.store.get_channel_open_record(&channel_id) {
                    if record.status != ChannelOpeningStatus::ChannelReady {
                        let failure_detail = match &reason {
                            StopReason::Abandon => {
                                format!("[Channel {}] Channel was abandoned", channel_id)
                            }
                            StopReason::AbortFunding => {
                                format!("[Channel {}] Funding transaction aborted", channel_id)
                            }
                            StopReason::AbortFundingWithDetail(detail) => detail.clone(),
                            StopReason::FundingFailed => {
                                format!("[Channel {}] Funding transaction failed", channel_id)
                            }
                            StopReason::FundingInputSpent => {
                                format!(
                                    "[Channel {}] Funding input spent by another committed transaction",
                                    channel_id
                                )
                            }
                            StopReason::FundingFailedWithDetail(detail) => detail.clone(),
                            StopReason::PeerDisConnected => {
                                format!(
                                    "[Channel {}] Peer disconnected during channel opening",
                                    channel_id
                                )
                            }
                            StopReason::Closed => format!(
                                "[Channel {}] Channel closed before becoming ready",
                                channel_id
                            ),
                        };
                        if record.failure_detail.is_none() {
                            record.fail(failure_detail);
                        } else {
                            record.update_status(ChannelOpeningStatus::Failed);
                        }
                        state.store.insert_channel_open_record(record);
                    }
                }
                let jit_peer = state.peer_channel_index.get_peer_by_channel_id(&channel_id);
                state.fail_jit_open_if_needed(channel_id, &reason).await;
                Box::pin(state.on_channel_actor_stopped(channel_id, reason)).await;
                if let Some(peer) = jit_peer {
                    state
                        .resume_waiting_jit_payments(&myself, peer, self.network_graph.clone())
                        .await;
                    state
                        .drain_jit_pumps(&myself, self.network_graph.clone())
                        .await;
                }
            }
            FiberActorEvent::ChannelSettlementCompleted(channel_id) => {
                self.shutdown_settlement_tracker.remove_cursor(&channel_id);
                if let Some(channel_actor) = state.channels.get(&channel_id) {
                    if let Err(err) = channel_actor.send_message(ChannelActorMessage::Event(
                        ChannelEvent::OnChainSettlementCompleted,
                    )) {
                        error!(
                            "Failed to notify channel {:?} about on-chain settlement completion: {:?}",
                            channel_id, err
                        );
                    }
                } else if let Some(mut actor_state) =
                    self.store.get_channel_actor_state(&channel_id)
                {
                    Box::pin(self.reconcile_onchain_tlcs_without_live_actor(
                        state,
                        &mut actor_state,
                        now_timestamp_as_millis_u64(),
                        true,
                    ))
                    .await;
                }
            }
            FiberActorEvent::ChannelSettlementRecovered(channel_id, record) => {
                let Some(current) = self.store.get_channel_actor_state(&channel_id) else {
                    return Ok(());
                };
                if !current.is_waiting_onchain_settlement()
                    || !current.matches_shutdown_settlement_record(&record)
                {
                    return Ok(());
                }

                if let Some(channel_actor) = state.channels.get(&channel_id) {
                    let _ = channel_actor.send_message(ChannelActorMessage::Event(
                        ChannelEvent::ShutdownSettlementRecovered(record),
                    ));
                } else if let Some(mut actor_state) =
                    self.store.get_channel_actor_state(&channel_id)
                {
                    Box::pin(self.reconcile_onchain_tlcs_without_live_actor(
                        state,
                        &mut actor_state,
                        now_timestamp_as_millis_u64(),
                        false,
                    ))
                    .await;
                }
            }
            _ => unreachable!("unexpected channel lifecycle event"),
        }
        Ok(())
    }

    async fn handle_funding_and_closing_event(
        state: &mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> crate::Result<()> {
        match event {
            FiberActorEvent::FundingTransactionPending(transaction, outpoint, channel_id) => {
                if let Some(mut record) = state.store.get_channel_open_record(&channel_id) {
                    record.update_status(ChannelOpeningStatus::FundingTxBroadcasted);
                    state.store.insert_channel_open_record(record);
                }
                Box::pin(state.on_funding_transaction_pending(channel_id, transaction, outpoint))
                    .await;
            }
            FiberActorEvent::ExternalFundingTransactionSubmitted(
                outpoint,
                channel_id,
                watched_inputs,
            ) => {
                state.pending_channels.insert(outpoint.clone(), channel_id);
                if let Err(err) = Box::pin(state.trace_tx(
                    outpoint.tx_hash().into(),
                    InFlightCkbTxKind::Funding(channel_id),
                    watched_inputs,
                    true,
                ))
                .await
                {
                    error!("Failed to watch external funding transaction: {}", err);
                }
            }
            FiberActorEvent::WatchPreBroadcastJitFunding(outpoint, channel_id) => {
                Box::pin(state.watch_pre_broadcast_jit_funding(channel_id, outpoint)).await;
            }
            FiberActorEvent::FundingTransactionConfirmed(
                outpoint,
                block_hash,
                tx_index,
                timestamp,
            ) => {
                state.inflight_tracers.remove(&outpoint.tx_hash().into());
                Box::pin(
                    state.on_funding_transaction_confirmed(
                        outpoint, block_hash, tx_index, timestamp,
                    ),
                )
                .await;
            }
            FiberActorEvent::FundingTransactionFailed {
                outpoint,
                input_spent,
            } => {
                state.inflight_tracers.remove(&outpoint.tx_hash().into());
                error!(
                    "Funding transaction failed: {:?} (input_spent={})",
                    outpoint, input_spent
                );
                Box::pin(state.on_funding_transaction_failed(outpoint, input_spent)).await;
            }
            FiberActorEvent::ClosingTransactionPending(channel_id, pubkey, tx, force) => {
                if state
                    .store
                    .get_channel_actor_state(&channel_id)
                    .is_some_and(|channel| channel.ensure_v2_not_quarantined().is_err())
                {
                    return Ok(());
                }
                Box::pin(state.on_closing_transaction_pending(
                    channel_id,
                    pubkey,
                    tx.clone(),
                    force,
                ))
                .await;
            }
            FiberActorEvent::ClosingTransactionConfirmed(
                pubkey,
                channel_id,
                tx_hash,
                force,
                close_by_us,
            ) => {
                state.inflight_tracers.remove(&tx_hash.clone().into());
                Box::pin(state.on_closing_transaction_confirmed(
                    &pubkey,
                    &channel_id,
                    tx_hash,
                    force,
                    close_by_us,
                ))
                .await;
            }
            _ => unreachable!("unexpected funding or closing event"),
        }
        Ok(())
    }

    async fn handle_tlc_remove_received_event(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> crate::Result<()> {
        let FiberActorEvent::TlcRemoveReceived(
            session_key,
            attempt_id,
            mut remove_tlc_reason,
            source,
        ) = event
        else {
            unreachable!("expected TlcRemoveReceived event");
        };
        let mut local_error = None;
        let mut completion = None;
        if let Some((channel_id, tlc_id)) = source {
            // Revalidate queued events against the persisted shutdown evidence.
            let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
                return Ok(());
            };
            let Some((tlc, error_code)) = collect_onchain_payer_failures(&channel, &self.store)
                .into_iter()
                .find(|(tlc, _)| tlc.tlc_id == tlc_id && tlc.session_key() == session_key)
            else {
                return Ok(());
            };
            let OnChainTimeoutTlcRole::OriginPayer {
                attempt_id: source_attempt_id,
            } = tlc.role
            else {
                return Ok(());
            };
            if source_attempt_id != attempt_id {
                return Ok(());
            }
            // The source determines the local failure; preserve a peer-recorded error packet
            // when the excluded TLC already received `RemoveTlcFail` before force-close.
            let has_recorded_fail = tlc.recorded_fail.is_some();
            remove_tlc_reason = tlc.remove_reason(error_code);
            // A missing payer record cannot accept this chain outcome. Acknowledge it
            // so CheckChannels stops selecting the same TLC.
            let acknowledge = |reason: RemoveTlcReason| {
                myself
                    .send_message(FiberActorMessage::new_command(
                        FiberActorCommand::OnChainTlcRemoveCompleted {
                            downstream_channel_id: channel_id,
                            downstream_tlc_id: tlc_id,
                            payment_hash: session_key.payment_hash,
                            reason,
                            completion: OnChainTlcRemoveCompletion::Payer,
                        },
                    ))
                    .map_err(|err| {
                        Error::InternalError(anyhow::anyhow!(
                            "failed to acknowledge on-chain TLC removal: {err}"
                        ))
                    })
            };
            // Manually added TLCs have no payer state to persist.
            let Some(id) = attempt_id else {
                acknowledge(remove_tlc_reason)?;
                return Ok(());
            };
            let Some(channel_outpoint) = channel.get_funding_transaction_outpoint() else {
                warn!(
                    "Will retry excluded payer TLC {:?}: funding outpoint missing",
                    tlc_id
                );
                return Ok(());
            };
            let Some(attempt) = self.store.get_attempt(session_key, id) else {
                warn!(
                    "Acknowledging on-chain payer TLC {:?}: payment attempt is gone",
                    tlc_id
                );
                acknowledge(remove_tlc_reason)?;
                return Ok(());
            };
            if self.store.get_payment_session(session_key).is_none() {
                warn!(
                    "Acknowledging on-chain payer TLC {:?}: payment session is gone",
                    tlc_id
                );
                acknowledge(remove_tlc_reason)?;
                return Ok(());
            }
            if !has_recorded_fail {
                local_error = Some(TlcErr::new_channel_fail(
                    error_code,
                    channel.get_local_pubkey(),
                    channel_outpoint.clone(),
                    None,
                ));
            }
            completion = Some(PaymentTlcRemoveContext {
                channel_id,
                tlc_id,
                channel_outpoint,
                tried_times: attempt.tried_times,
            });
        }
        // When a node is restarted, RemoveTLC will also be resent if necessary
        Box::pin(self.on_remove_tlc_event(
            myself.clone(),
            state,
            session_key,
            attempt_id,
            remove_tlc_reason,
            local_error,
            completion,
        ))
        .await;
        #[cfg(debug_assertions)]
        {
            if let Some(payment_session) = self.store.get_payment_session(session_key) {
                debug_event!(
                    myself,
                    format!(
                        "after on_remove_tlc_event session_status: {:?}",
                        payment_session.status
                    )
                );
            }
        }
        Ok(())
    }

    async fn handle_external_funding_accepted_event(
        state: &mut FiberActorState<S, C>,
        event: FiberActorEvent,
    ) -> crate::Result<()> {
        let FiberActorEvent::ChannelAcceptedForExternalFunding {
            peer_id,
            new_channel_id,
            old_channel_id,
            funding_amount,
            remote_funding_amount,
            funding_source_lock_script,
            funding_source_lock_script_cell_deps,
            funding_cell_lock_script,
            funding_udt_type_script,
            local_reserved_ckb_amount,
            remote_reserved_ckb_amount,
            funding_fee_rate,
        } = event
        else {
            unreachable!("expected ChannelAcceptedForExternalFunding event");
        };
        assert_ne!(
            new_channel_id, old_channel_id,
            "new and old channel id must be different"
        );

        // Update channel mapping
        if let Some(peer_pubkey) = state.peer_channel_index.get_pubkey(&peer_id) {
            if let Some(channel) = state.channels.remove(&old_channel_id) {
                debug!(
                    "Channel accepted for external funding: {:?} -> {:?}",
                    old_channel_id, new_channel_id
                );
                state.channels.insert(new_channel_id, channel);
                state.peer_channel_index.replace_channel(
                    peer_pubkey,
                    old_channel_id,
                    new_channel_id,
                );
            }
        }

        state.move_channel_open_record_to_final_id(&old_channel_id, new_channel_id);

        // Move the pending reply to the final channel id. The actual RPC response is
        // sent only after tx collaboration finishes and the unsigned tx is frozen.
        let reply = state
            .pending_external_funding_replies
            .remove(&old_channel_id)
            .or_else(|| {
                state
                    .pending_external_funding_replies
                    .remove(&new_channel_id)
            });

        if let Some(reply) = reply {
            // Build the local unsigned tx. External funding passes a custom funding
            // source lock and optional extra cell deps; the shared builder handles both
            // internal and external funding paths.
            let request = FundingRequest {
                script: funding_source_lock_script.clone(),
                udt_type_script: funding_udt_type_script,
                local_amount: funding_amount,
                remote_amount: remote_funding_amount,
                funding_fee_rate,
                local_reserved_ckb_amount,
                remote_reserved_ckb_amount,
                sponsor_remote_reserve: false,
            };

            let funding_tx = FundingTx::new();
            let (send, recv) = oneshot::channel::<Result<FundingTx, FundingError>>();
            let rpc_reply = RpcReplyPort::from(send);

            let _ = state
                .chain_actor
                .send_message(CkbChainMessage::BuildUnsignedFundingTx {
                    funding_tx,
                    request,
                    funding_source_lock_script,
                    funding_source_lock_script_cell_deps,
                    funding_cell_lock_script,
                    reply: rpc_reply,
                });

            match Box::pin(ractor::concurrency::timeout(
                Duration::from_millis(DEFAULT_CHAIN_ACTOR_TIMEOUT),
                recv,
            ))
            .await
            {
                Ok(Ok(Ok(built_tx))) => {
                    if let Some(tx) = built_tx.into_inner() {
                        debug!(
                            "Starting external funding tx collaboration for channel {:?} with locally built tx {:?}",
                            new_channel_id,
                            tx.hash()
                        );
                        state
                            .pending_external_funding_replies
                            .insert(new_channel_id, reply);
                        if let Err(e) = Box::pin(state.send_command_to_channel(
                            new_channel_id,
                            ChannelCommand::TxCollaborationCommand(
                                TxCollaborationCommand::TxUpdate(TxUpdateCommand {
                                    transaction: tx.data(),
                                }),
                            ),
                        ))
                        .await
                        {
                            error!("Failed to start external funding tx collaboration: {:?}", e);
                            state.reply_tenant_opening(
                                new_channel_id,
                                Err(format!(
                                    "Failed to start external funding tx collaboration: {e}"
                                )),
                            );
                            if let Some(reply) = state
                                .pending_external_funding_replies
                                .remove(&new_channel_id)
                            {
                                let _ = reply.send(Err(format!(
                                    "Failed to start external funding tx collaboration: {}",
                                    e
                                )));
                            }
                        }
                    } else {
                        error!("Built funding tx is empty for channel {:?}", new_channel_id);
                        state.reply_tenant_opening(
                            new_channel_id,
                            Err("Failed to build unsigned funding tx: empty result".into()),
                        );
                        let _ = reply.send(Err(
                            "Failed to build unsigned funding tx: empty result".to_string(),
                        ));
                    }
                }
                Ok(Ok(Err(e))) => {
                    error!(
                        "Failed to build unsigned funding tx for channel {:?}: {:?}",
                        new_channel_id, e
                    );
                    state.reply_tenant_opening(
                        new_channel_id,
                        Err(format!("Failed to build unsigned funding tx: {e}")),
                    );
                    let _ = reply.send(Err(format!("Failed to build unsigned funding tx: {}", e)));
                }
                Ok(Err(e)) => {
                    error!(
                        "Channel recv error for channel {:?}: {:?}",
                        new_channel_id, e
                    );
                    state.reply_tenant_opening(
                        new_channel_id,
                        Err(format!("Channel recv error: {e}")),
                    );
                    let _ = reply.send(Err(format!("Channel recv error: {}", e)));
                }
                Err(_) => {
                    error!(
                        "Timeout waiting for unsigned funding tx for channel {:?}",
                        new_channel_id
                    );
                    state.reply_tenant_opening(
                        new_channel_id,
                        Err("Timeout waiting for unsigned funding tx".into()),
                    );
                    let _ = reply.send(Err("Timeout waiting for unsigned funding tx".to_string()));
                }
            }
        } else {
            warn!(
                "No pending reply found for external funding channel {:?} (old: {:?})",
                new_channel_id, old_channel_id
            );
        }
        Ok(())
    }

    fn handle_sync_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            #[cfg(test)]
            FiberActorCommand::Test(command) => NetworkActor::handle_test_command(state, command),
            FiberActorCommand::RegisterInProcessPeer {
                pubkey,
                actor,
                features,
                reply,
            } => {
                let result = if pubkey == state.get_public_key() {
                    Err("cannot register the local Fiber endpoint as its own peer".to_string())
                } else if !features.supports_channel_v2()
                    || !state.features.compatible_with(&features)
                {
                    Err("in-process peer requires compatible CHANNEL_V2 features".to_string())
                } else if state.in_process_peers.get(&pubkey).is_some_and(|peer| {
                    peer.actor != actor && peer.actor.get_status() < ractor::ActorStatus::Stopping
                }) {
                    Err(format!(
                        "in-process peer {pubkey:?} is already owned by another actor"
                    ))
                } else {
                    state
                        .in_process_peers
                        .insert(pubkey, InProcessPeer { actor, features });
                    Ok(())
                };
                let _ = reply.send(result);
            }
            FiberActorCommand::UnregisterInProcessPeer(pubkey) => {
                state.disconnect_in_process_peer(pubkey);
            }
            FiberActorCommand::CheckChannelsShutdown => {
                let mut waiting_settlement_channels = HashSet::new();
                for (_pubkey, channel_id, channel_state) in self.store.get_channel_states(None) {
                    if matches!(
                        channel_state,
                        ChannelState::ChannelReady
                            | ChannelState::ShuttingDown(..)
                            | ChannelState::AwaitingChannelReady(_)
                    ) {
                        if let Some(actor_state) = self.store.get_channel_actor_state(&channel_id) {
                            let funding_lock_script = state
                                .get_cached_channel_funding_lock_script(channel_id, &actor_state);
                            let chain_client = self.chain_client.clone();
                            let myself_clone = myself.clone();
                            crate::tasks::spawn(async move {
                                Self::check_channel_shutdown(
                                    chain_client,
                                    myself_clone,
                                    channel_id,
                                    funding_lock_script,
                                )
                                .await;
                            });
                        }
                    } else if matches!(
                        channel_state,
                        ChannelState::Closed(flags)
                            if flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT)
                    ) {
                        if let Some(actor_state) = self.store.get_channel_actor_state(&channel_id) {
                            if actor_state.is_onchain_settlement_confirmed()
                                && actor_state
                                    .load_shutdown_settlement_record(&self.store)
                                    .is_some()
                            {
                                self.shutdown_settlement_tracker.remove_cursor(&channel_id);
                                continue;
                            }
                            waiting_settlement_channels.insert(channel_id);
                            let Some(in_flight_guard) =
                                self.shutdown_settlement_tracker.try_acquire(channel_id)
                            else {
                                debug!(
                                    "Skipping overlapping shutdown settlement check for channel {:?}",
                                    channel_id
                                );
                                continue;
                            };
                            let chain_client = self.chain_client.clone();
                            let myself_clone = myself.clone();
                            let store = self.store.clone();
                            let tracker = self.shutdown_settlement_tracker.clone();
                            crate::tasks::spawn(async move {
                                let _guard = in_flight_guard;
                                Self::check_channel_shutdown_settlement(
                                    chain_client,
                                    myself_clone,
                                    actor_state,
                                    store,
                                    tracker,
                                )
                                .await;
                            });
                        }
                    }
                }
                self.shutdown_settlement_tracker
                    .retain_cursors(&waiting_settlement_channels);
            }
            FiberActorCommand::SettleHoldTlcSet(payment_hash) => {
                self.settle_hold_tlc_set(myself, state, payment_hash);
            }
            FiberActorCommand::SettleReceivedHoldTlcSet(payment_hash) => {
                self.settle_received_hold_tlc_set(myself, state, payment_hash);
            }
            FiberActorCommand::SettleOnChainFulfilledInvoice(payment_hash) => {
                self.settle_onchain_fulfilled_invoice(payment_hash);
            }
            FiberActorCommand::GetV2PaymentExecution(hash, attempt_id, reply) => {
                let execution = attempt_id
                    .and_then(|id| self.store.get_attempt(hash, id))
                    .map(|attempt| attempt.tried_times);
                let _ = reply.send(execution);
            }
            FiberActorCommand::RelayOnChainTlcRemove {
                downstream_channel_id,
                downstream_tlc_id,
                forwarding_channel_id,
                forwarding_tlc_id,
                payment_hash,
                reason,
            } => {
                self.forward_onchain_tlc_remove_upstream(
                    myself,
                    state,
                    downstream_channel_id,
                    downstream_tlc_id,
                    forwarding_channel_id,
                    forwarding_tlc_id,
                    payment_hash,
                    reason,
                );
            }
            FiberActorCommand::RemoveTlcResult {
                channel_id,
                tlc_id,
                hold_payment_hash,
                result,
            } => {
                state.pending_remove_tlcs.remove(&(channel_id, tlc_id));
                match result {
                    Ok(()) => {
                        // Applied live removals already deleted the hold row inside `ChannelActor`
                        // before replying, so avoid a redundant SQLite delete here.
                    }
                    Err(ProcessingChannelError::WaitingTlcAck) => {
                        if let Some(payment_hash) = hold_payment_hash {
                            self.store
                                .remove_payment_hold_tlc(&payment_hash, &channel_id, tlc_id);
                        }
                    }
                    Err(err) => {
                        error!(
                            "Failed to remove tlc {:?} for channel {:?}: {}",
                            tlc_id, channel_id, err
                        );
                    }
                }
            }
            FiberActorCommand::SettleTlcSet(payment_hash, channel_tlc_ids) => {
                self.settle_tlc_set(myself, state, payment_hash, channel_tlc_ids);
            }
            FiberActorCommand::TimeoutHoldTlc(payment_hash, channel_id, tlc_id) => {
                self.timeout_hold_tlc(myself, state, payment_hash, channel_id, tlc_id);
            }
            FiberActorCommand::SubmitChannelSignature(command, reply) => {
                let SubmitChannelSignatureCommand {
                    channel_id,
                    request_id,
                    partial_signature,
                    next_material,
                } = command;
                let Some(channel) = state.channels.get(&channel_id) else {
                    let _ = reply.send(Err(format!("channel {:?} not found", channel_id)));
                    return Ok(());
                };
                channel.send_message(ChannelActorMessage::SignerNotification(
                    ChannelSigner::apply_submitted(
                        channel_id,
                        request_id,
                        partial_signature,
                        next_material,
                        Some(reply),
                    ),
                ))?;
            }
            #[cfg(any(test, feature = "bench"))]
            FiberActorCommand::GetChannelActor(channel_id, reply) => {
                let _ = reply.send(state.channels.get(&channel_id).cloned());
            }
            FiberActorCommand::VerifyFundingTx {
                peer: _,
                local_tx,
                remote_tx,
                funding_cell_lock_script,
                funding_udt_type_script,
                funding_source_lock_script,
                funding_fee_rate,
                reply,
            } => {
                let _ = self
                    .chain_actor
                    .send_message(CkbChainMessage::VerifyFundingTx {
                        local_tx,
                        remote_tx,
                        reply,
                        funding_cell_lock_script,
                        funding_udt_type_script,
                        funding_source_lock_script,
                        funding_fee_rate,
                    });
            }
            FiberActorCommand::NotifyFundingTx(tx) => {
                let _ = self
                    .chain_actor
                    .send_message(CkbChainMessage::AddFundingTx(tx.into()));
            }
            FiberActorCommand::CheckChannelShutdown(channel_id, rpc_reply) => {
                if let Some(channel_state) = self.store.get_channel_actor_state(&channel_id) {
                    let funding_lock_script =
                        state.get_cached_channel_funding_lock_script(channel_id, &channel_state);
                    let chain_client = self.chain_client.clone();
                    let myself_clone = myself.clone();
                    crate::tasks::spawn(async move {
                        Self::check_channel_shutdown(
                            chain_client,
                            myself_clone,
                            channel_id,
                            funding_lock_script,
                        )
                        .await;
                    });
                    let _ = rpc_reply.send(Ok(()));
                } else {
                    tracing::debug!(
                        "stop check channel shutdown, can't find {channel_id:?} actor state"
                    );
                    let _ = rpc_reply.send(Err(format!("Channel not found: {:?}", channel_id)));
                }
            }
            FiberActorCommand::GetPayment(payment_hash, reply) => {
                match self.on_get_payment(&payment_hash) {
                    Ok(payment) => {
                        let _ = reply.send(Ok(payment));
                    }
                    Err(e) => {
                        let _ = reply.send(Err(e.to_string()));
                    }
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            FiberActorCommand::GetHostedTenantActivity(reply) => {
                if !reply.is_closed() {
                    let _ = reply.send(state.hosted_tenant_activity());
                }
            }
            FiberActorCommand::InspectBufferedTrampolineUpstream { request, reply } => {
                let _ = reply.send(buffered_trampoline_request_status(&state.store, &request));
            }
            FiberActorCommand::GetInflightPaymentCount(reply) => {
                let _ = reply.send(Ok(state.inflight_payments.len() as u32));
            }
            FiberActorCommand::GetPendingAcceptChannels(rpc) => {
                state.prune_expired_to_be_accepted_channels();
                let pending = state
                    .to_be_accepted_channels
                    .map
                    .iter()
                    .map(
                        |(channel_id, (pubkey, pending_open))| PendingAcceptChannel {
                            channel_id: *channel_id,
                            pubkey: *pubkey,
                            funding_amount: pending_open.open_channel.funding_amount,
                            udt_type_script: pending_open
                                .open_channel
                                .funding_udt_type_script
                                .clone(),
                            commitment_delay_epoch: pending_open
                                .open_channel
                                .commitment_delay_epoch,
                            created_at: state
                                .store
                                .get_channel_open_record(channel_id)
                                .map(|r| r.created_at)
                                .unwrap_or_else(crate::now_timestamp_as_millis_u64),
                        },
                    )
                    .collect::<Vec<_>>();
                let _ = rpc.send(Ok(pending));
            }
            FiberActorCommand::SettleInvoice(hash, preimage, reply) => {
                let _ = reply.send(self.settle_invoice(&myself, hash, preimage));
            }
            FiberActorCommand::CancelInvoice(hash, reply) => {
                let _ = reply.send(self.cancel_invoice(&myself, hash));
            }
            FiberActorCommand::AddInvoice(invoice, preimage, reply) => {
                let _ = reply.send(self.add_invoice(invoice, preimage));
            }
            FiberActorCommand::GetInvoice(payment_hash, reply) => {
                let result = self
                    .store
                    .get_invoice(&payment_hash)
                    .ok_or(InvoiceError::InvoiceNotFound)
                    .and_then(|invoice| {
                        let status = self
                            .store
                            .get_invoice_status(&payment_hash)
                            .ok_or(InvoiceError::InvoiceNotFound)?;
                        let status = match status {
                            CkbInvoiceStatus::Open if invoice.is_expired() => {
                                CkbInvoiceStatus::Expired
                            }
                            status => status,
                        };
                        Ok((invoice, status))
                    });
                let _ = reply.send(result);
            }
            _ => unreachable!("unexpected sync fiber actor command"),
        }
        Ok(())
    }

    fn handle_command<'a>(
        &'a self,
        myself: FiberActorRef,
        state: &'a mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> BoxedFiberFuture<'a, crate::Result<()>> {
        match command {
            command @ (FiberActorCommand::SendFiberMessage(..)
            | FiberActorCommand::ActivateInProcessPeer(..)
            | FiberActorCommand::DisconnectPeerForChannelOverflow(..)) => Box::pin(
                Self::handle_network_peer_and_message_command(state, command),
            ),
            #[cfg(test)]
            command @ FiberActorCommand::Test(crate::tests::TestCommand::ReleaseHeldMessages(
                ..,
            )) => Box::pin(Self::handle_network_peer_and_message_command(
                state, command,
            )),
            command @ (FiberActorCommand::CheckChannels
            | FiberActorCommand::OpenChannel(..)
            | FiberActorCommand::AcceptChannel(..)
            | FiberActorCommand::AbandonChannel(..)
            | FiberActorCommand::ControlFiberChannel(..)
            | FiberActorCommand::RemoteForceShutdownChannel(..)) => {
                Box::pin(self.handle_channel_lifecycle_command(myself, state, command))
            }
            command @ (FiberActorCommand::PaymentTlcUpdated(..)
            | FiberActorCommand::ReconcileOnChainPayerTlc { .. }
            | FiberActorCommand::CompleteClosedLocalAdd { .. }
            | FiberActorCommand::RelayV2RemoveEffect { .. }
            | FiberActorCommand::OnChainTlcRemoveCompleted { .. }) => {
                Box::pin(self.handle_tlc_settlement_command(myself, state, command))
            }
            command @ (FiberActorCommand::SendPaymentOnionPacket(..)
            | FiberActorCommand::SendPayment(..)
            | FiberActorCommand::SendPaymentWithRouter(..)
            | FiberActorCommand::BuildPaymentRouter(..)
            | FiberActorCommand::MaybeOpenJitChannel(..)
            | FiberActorCommand::OpenPlannedJitChannel(..)
            | FiberActorCommand::PreBroadcastJitTimeout(..)
            | FiberActorCommand::BroadcastPreBroadcastJit(..)
            | FiberActorCommand::GetJitInvoiceTerms(..)
            | FiberActorCommand::JitUpstreamTlcRemoved(..)
            | FiberActorCommand::JitOfflineHoldTimeout(..)) => {
                Box::pin(self.handle_payment_command(myself, state, command))
            }
            command @ (FiberActorCommand::UpdateChannelFunding(..)
            | FiberActorCommand::SignFundingTx(..)
            | FiberActorCommand::RetryUpdateChannelFunding(..)
            | FiberActorCommand::RetrySignFundingTx(..)
            | FiberActorCommand::OpenTenantChannel { .. }
            | FiberActorCommand::OpenChannelWithExternalFunding(..)
            | FiberActorCommand::SubmitSignedFundingTx { .. }) => {
                Box::pin(self.handle_funding_command(myself, state, command))
            }
            #[cfg(not(target_arch = "wasm32"))]
            command @ (FiberActorCommand::DispatchBufferedTrampoline { .. }
            | FiberActorCommand::CompleteTrampolineAdmission { .. }
            | FiberActorCommand::ReconcileBufferedTrampolineSettlement { .. }
            | FiberActorCommand::FailBufferedTrampoline { .. }
            | FiberActorCommand::SettleLspPaymentOutcome { .. }) => {
                Box::pin(self.handle_trampoline_command(myself, state, command))
            }
            #[cfg(not(target_arch = "wasm32"))]
            command @ (FiberActorCommand::TryStopHostedTenantIfIdle { .. }
            | FiberActorCommand::FinishTryStopHostedTenantIfIdle { .. }) => Box::pin(
                Self::handle_hosted_tenant_eviction_command(myself, state, command),
            ),
            command => Box::pin(std::future::ready(
                self.handle_sync_command(myself, state, command),
            )),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn count_untracked_live_children(
        myself: &FiberActorRef,
        state: &FiberActorState<S, C>,
    ) -> usize {
        // Full `NetworkActor` instances (used by some integration test fixtures) also link
        // long-lived P2P/gossip children; only `HostedTenantActor` (`public_network.is_none()`)
        // exclusively links channel/payment/tx-tracer children.
        if myself.public_network.is_some() {
            return 0;
        }
        myself
            .get_cell()
            .get_children()
            .into_iter()
            .filter(|child| {
                child.get_status() != ractor::ActorStatus::Stopped
                    && !state
                        .channels
                        .values()
                        .any(|channel| channel.get_id() == child.get_id())
            })
            .count()
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn format_hosted_tenant_busy(
        activity: HostedTenantActivity,
        untracked_children: usize,
    ) -> String {
        format!(
            "hosted tenant runtime is busy: {} in-flight payments, {} active TLCs, {} pending channel operations",
            activity.inflight_payments,
            activity.active_tlcs,
            activity.pending_channel_operations + untracked_children
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn handle_hosted_tenant_eviction_command(
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        use futures::stream::{FuturesUnordered, StreamExt};

        match command {
            FiberActorCommand::TryStopHostedTenantIfIdle { gate, reply } => {
                if gate.is_cancelled() || reply.is_closed() {
                    return Ok(());
                }
                let activity = state.hosted_tenant_activity();
                let untracked_children = Self::count_untracked_live_children(&myself, state);
                if !activity.is_idle() || untracked_children > 0 {
                    let _ = reply.send(Err(Self::format_hosted_tenant_busy(
                        activity,
                        untracked_children,
                    )));
                    return Ok(());
                }
                let start_epoch = state.hosted_activity_epoch;
                let live_channels: Vec<ActorRef<ChannelActorMessage>> =
                    state.channels.values().cloned().collect();
                if live_channels.is_empty() {
                    // Self-enqueue Phase 2 so any queued notifications/events behind this
                    // command drain and advance `hosted_activity_epoch` before stopping.
                    let _ = myself.send_message(FiberActorMessage::new_command(
                        FiberActorCommand::FinishTryStopHostedTenantIfIdle {
                            gate,
                            start_epoch,
                            all_channels_idle: true,
                            reply,
                        },
                    ));
                    return Ok(());
                }
                let myself_clone = myself.clone();
                crate::tasks::spawn(async move {
                    if gate.is_cancelled() || reply.is_closed() {
                        return;
                    }
                    let mut checks = FuturesUnordered::new();
                    for channel in live_channels {
                        checks.push(async move {
                            matches!(
                                call_t!(
                                    channel,
                                    |tx| ChannelActorMessage::Command(
                                        ChannelCommand::CheckHostedTenantIdle(tx)
                                    ),
                                    HOSTED_TENANT_IDLE_BARRIER_TIMEOUT_MS
                                ),
                                Ok(true)
                            )
                        });
                    }
                    let mut all_channels_idle = true;
                    while let Some(channel_idle) = checks.next().await {
                        if gate.is_cancelled() || reply.is_closed() {
                            return;
                        }
                        if !channel_idle {
                            all_channels_idle = false;
                            break;
                        }
                    }
                    if gate.is_cancelled() || reply.is_closed() {
                        return;
                    }
                    let _ = myself_clone.send_message(FiberActorMessage::new_command(
                        FiberActorCommand::FinishTryStopHostedTenantIfIdle {
                            gate,
                            start_epoch,
                            all_channels_idle,
                            reply,
                        },
                    ));
                });
            }
            FiberActorCommand::FinishTryStopHostedTenantIfIdle {
                gate,
                start_epoch,
                all_channels_idle,
                reply,
            } => {
                if gate.is_cancelled() || reply.is_closed() {
                    return Ok(());
                }
                if !all_channels_idle {
                    let _ = reply.send(Err(
                        "hosted tenant runtime is busy: channel actor has pending work or did not confirm idle"
                            .to_string(),
                    ));
                    return Ok(());
                }
                if state.hosted_activity_epoch != start_epoch {
                    let _ = reply.send(Err(
                        "hosted tenant runtime became busy during idle confirmation".to_string(),
                    ));
                    return Ok(());
                }
                let activity = state.hosted_tenant_activity();
                let untracked_children = Self::count_untracked_live_children(&myself, state);
                if !activity.is_idle() || untracked_children > 0 {
                    let _ = reply.send(Err(Self::format_hosted_tenant_busy(
                        activity,
                        untracked_children,
                    )));
                    return Ok(());
                }
                if reply.is_closed() || !gate.try_accept() {
                    return Ok(());
                }
                // Stop linked children while `HostedTenantActor` is still `Running` with an open
                // mailbox so any final child message send never panics on a closed parent mailbox.
                stop_children_and_wait_all(
                    &myself.get_cell(),
                    Some("hosted tenant runtime evicted".to_string()),
                    Some(HOSTED_TENANT_CHILD_STOP_TIMEOUT),
                )
                .await;
                if state
                    .channels
                    .values()
                    .all(|actor| actor.get_status() == ractor::ActorStatus::Stopped)
                {
                    state.persist_live_channels_offline_for_shutdown();
                    state.channels.clear();
                }
                myself.stop(Some("hosted tenant runtime evicted".to_string()));
                let _ = reply.send(Ok(()));
            }
            _ => unreachable!("unexpected hosted tenant eviction command"),
        }
        Ok(())
    }

    async fn handle_network_peer_and_message_command(
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            FiberActorCommand::SendFiberMessage(message_with_target) => {
                #[cfg(test)]
                if tests::hold_fiber_message(state, &message_with_target) {
                    return Ok(());
                }
                let FiberMessageWithTarget { target, message } = message_with_target;
                Box::pin(state.send_fiber_message(&target, message)).await?;
            }
            #[cfg(test)]
            FiberActorCommand::Test(crate::tests::TestCommand::ReleaseHeldMessages(reply)) => {
                NetworkActor::release_held_messages(state, reply).await;
            }
            FiberActorCommand::ActivateInProcessPeer(pubkey, reply) => {
                let result = if !state.in_process_peers.contains_key(&pubkey) {
                    Err(format!("in-process peer {pubkey:?} is not registered"))
                } else {
                    if let Some(channel_ids) = state.peer_channel_index.get_channels(&pubkey) {
                        for channel_id in channel_ids {
                            if let Err(error) =
                                Box::pin(state.reestablish_channel(channel_id)).await
                            {
                                error!(
                                    "Failed to reestablish in-process channel {:x}: {:?}",
                                    channel_id, error
                                );
                            }
                        }
                    }
                    Ok(())
                };
                let _ = reply.send(result);
            }
            FiberActorCommand::DisconnectPeerForChannelOverflow(channel_id) => {
                let Some(channel) = state.store.get_channel_actor_state(&channel_id) else {
                    return Ok(());
                };
                let pubkey = channel.get_remote_pubkey();
                if !state.peer_channel_index.has_channel(&pubkey, &channel_id) {
                    return Ok(());
                }
                if let Some(peer) = state.in_process_peers.get(&pubkey) {
                    let _ = peer.actor.send_message(FiberActorMessage::new_command(
                        FiberActorCommand::UnregisterInProcessPeer(state.get_public_key()),
                    ));
                    state.disconnect_in_process_peer(pubkey);
                }
                if let Some(peer) = state.p2p_peers.get(&pubkey) {
                    Box::pin(peer.control.disconnect(peer.session_id)).await?;
                }
            }
            _ => unreachable!("unexpected network peer/message command"),
        }
        Ok(())
    }

    async fn handle_channel_lifecycle_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            FiberActorCommand::CheckChannels => {
                state.prune_expired_to_be_accepted_channels();
                let pending_pb: Vec<PersistedPreBroadcastJit> = state
                    .store
                    .iter_pre_broadcast_jits()
                    .into_iter()
                    .filter(|r| r.broadcast_authorized && !r.broadcast_started)
                    .collect();
                for record in pending_pb {
                    state.broadcast_pre_broadcast_jit_record(&record).await;
                }
                let now = now_timestamp_as_millis_u64();

                for (_pubkey, channel_id, channel_state) in self.store.get_channel_states(None) {
                    if should_reconcile_closed_channel_without_live_actor(channel_state) {
                        if state.channels.contains_key(&channel_id) {
                            continue;
                        }
                        let Some(mut actor_state) = self.store.get_channel_actor_state(&channel_id)
                        else {
                            continue;
                        };
                        Box::pin(self.reconcile_onchain_tlcs_without_live_actor(
                            state,
                            &mut actor_state,
                            now,
                            false,
                        ))
                        .await;
                    }
                }

                self.retry_hold_tlc_sets(&myself, false);
            }
            FiberActorCommand::OpenChannel(open_channel, reply) => {
                let network_graph = self.network_graph.clone();
                match Box::pin(state.create_outbound_channel(open_channel, network_graph)).await {
                    Ok((_, channel_id)) => {
                        let _ = reply.send(Ok(OpenChannelResponse { channel_id }));
                    }
                    Err(err) => {
                        error!("Failed to create channel: {}", err);
                        let _ = reply.send(Err(err.to_string()));
                    }
                }
            }
            FiberActorCommand::AcceptChannel(accept_channel, reply) => {
                match Box::pin(state.create_inbound_channel(accept_channel)).await {
                    Ok((_, old_channel_id, new_channel_id)) => {
                        let _ = reply.send(Ok(AcceptChannelResponse {
                            old_channel_id,
                            new_channel_id,
                        }));
                    }
                    Err(err) => {
                        error!("Failed to accept channel: {}", err);
                        let _ = reply.send(Err(err.to_string()));
                    }
                }
            }
            FiberActorCommand::AbandonChannel(channel_id, reply) => {
                match Box::pin(state.abandon_channel(channel_id)).await {
                    Ok(_) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(err) => {
                        error!("Failed to abandon channel: {}", err);
                        let _ = reply.send(Err(err.to_string()));
                    }
                }
            }
            FiberActorCommand::ControlFiberChannel(c) => {
                Box::pin(state.send_command_to_channel(c.channel_id, c.command)).await?;
            }
            FiberActorCommand::RemoteForceShutdownChannel(channel_id, response) => {
                if let Some(shutdown_tx_response) = response {
                    Box::pin(self.handle_remote_channel_shutdown(
                        myself,
                        channel_id,
                        shutdown_tx_response,
                    ))
                    .await;
                }
            }
            _ => unreachable!("unexpected channel lifecycle command"),
        }
        Ok(())
    }

    async fn handle_tlc_settlement_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            FiberActorCommand::PaymentTlcUpdated(session_key) => {
                if let Some(session) = self.store.get_payment_session(session_key) {
                    if session.status == PaymentStatus::Failed
                        && !session.has_outstanding_channel_work(&self.store)
                    {
                        self.store.publish_payment_result(session_key);
                    }
                }
                let trigger_mpp_recovery = state
                    .pending_closed_add_mpp_recoveries
                    .contains(&session_key)
                    && self
                        .store
                        .get_payment_session(session_key)
                        .is_some_and(|session| can_recover_failed_mpp_part(&session, &self.store));
                if trigger_mpp_recovery {
                    state.pending_closed_add_mpp_recoveries.remove(&session_key);
                    state.pending_mpp_recoveries.insert(session_key);
                }
                // A draining actor must consume the final acknowledgement too.
                if state.inflight_payments.contains_key(&session_key)
                    || self
                        .store
                        .get_payment_session(session_key)
                        .is_some_and(|session| {
                            !session.status.is_final()
                                || session.has_pending_payment_work(&self.store)
                        })
                {
                    Box::pin(self.resume_payment_actor_and_send_command(
                        myself.clone(),
                        state,
                        session_key,
                        PaymentActorMessage::TlcUpdated,
                    ))
                    .await;
                } else {
                    Box::pin(state.resolve_trampoline_upstream(myself.clone(), session_key, None))
                        .await;
                }
                if trigger_mpp_recovery {
                    Box::pin(self.resume_payment_actor_and_send_command(
                        myself,
                        state,
                        session_key,
                        PaymentActorMessage::RecoverFailedMpp(None),
                    ))
                    .await;
                }
            }
            FiberActorCommand::ReconcileOnChainPayerTlc {
                channel_id,
                tlc_id,
                payment_hash,
                attempt_id,
                payment_preimage,
                reply,
            } => {
                let result = Box::pin(self.reconcile_onchain_payer_tlc(
                    state,
                    channel_id,
                    tlc_id,
                    payment_hash,
                    attempt_id,
                    payment_preimage,
                ))
                .await;
                if let Err(err) = &result {
                    warn!(
                        "Failed to reconcile on-chain payer TLC {:?} in channel {:?}: {}",
                        tlc_id, channel_id, err
                    );
                }
                let _ = reply.send(result);
            }
            FiberActorCommand::CompleteClosedLocalAdd {
                channel_id,
                command,
                reply,
            } => {
                let Some(source) = self.store.get_channel_actor_state(&channel_id) else {
                    let _ = reply.send(Err("Closed Add source not found".to_owned()));
                    return Ok(());
                };
                if !matches!(source.state, ChannelState::Closed(_))
                    || command.previous_tlc.is_some()
                    || command.attempt_id.is_none()
                    || !source
                        .retryable_tlc_operations
                        .contains(&RetryableTlcOperation::AddTlc(*command.clone()))
                {
                    let _ = reply.send(Err("Closed Add source identity mismatch".to_owned()));
                    return Ok(());
                }
                if source
                    .tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .chain(source.session.remove_effects.iter().map(|(tlc, _)| tlc))
                    .any(|tlc| {
                        tlc.session_key() == command.session_key()
                            && tlc.attempt_id == command.attempt_id
                            && tlc.onion_packet == command.onion_packet
                            && tlc.amount == command.amount
                            && tlc.expiry == command.expiry
                    })
                {
                    let _ = reply.send(Ok(()));
                    return Ok(());
                }
                let Some(channel_outpoint) = source.get_funding_transaction_outpoint() else {
                    let _ = reply.send(Err("Closed Add source has no funding outpoint".to_owned()));
                    return Ok(());
                };
                let session_key = command.session_key();
                if self
                    .store
                    .get_payment_session(session_key)
                    .is_some_and(|session| can_recover_failed_mpp_session(&session))
                {
                    state.pending_closed_add_mpp_recoveries.insert(session_key);
                }
                Box::pin(self.resume_payment_actor_and_send_command(
                    myself,
                    state,
                    session_key,
                    PaymentActorMessage::CompleteClosedLocalAdd {
                        channel_id,
                        channel_outpoint,
                        command,
                        reply,
                    },
                ))
                .await;
            }
            FiberActorCommand::RelayV2RemoveEffect {
                channel_id,
                tlc,
                execution,
            } => {
                let Some(reason) = tlc.removed_reason.clone() else {
                    return Ok(());
                };
                // Validate against the durable source outbox rather than the volatile sender.
                let Some(source) = self.store.get_channel_actor_state(&channel_id) else {
                    return Ok(());
                };
                if !{
                    let session = &source.session;
                    session
                        .remove_effects
                        .iter()
                        .any(|(pending, bound)| pending == tlc.as_ref() && *bound == execution)
                } {
                    return Ok(());
                }
                if let Some((upstream, upstream_tlc)) = tlc.forwarding_tlc {
                    let Ok(backward) = reason.backward(&tlc.shared_secret) else {
                        return Ok(());
                    };
                    self.forward_onchain_tlc_remove_upstream(
                        myself,
                        state,
                        channel_id,
                        tlc.tlc_id,
                        upstream,
                        upstream_tlc,
                        tlc.payment_hash,
                        backward,
                    );
                } else if let (Some(_), Some(execution), Some(outpoint)) = (
                    tlc.attempt_id,
                    execution,
                    source.get_funding_transaction_outpoint(),
                ) {
                    Box::pin(self.on_remove_tlc_event(
                        myself,
                        state,
                        tlc.session_key(),
                        tlc.attempt_id,
                        reason,
                        None,
                        Some(PaymentTlcRemoveContext {
                            channel_id,
                            tlc_id: tlc.tlc_id,
                            channel_outpoint: outpoint,
                            tried_times: execution,
                        }),
                    ))
                    .await;
                } else if tlc.attempt_id.is_none() {
                    self.confirm_onchain_tlc_remove_relay(
                        state,
                        channel_id,
                        tlc.tlc_id,
                        tlc.payment_hash,
                        reason,
                    );
                }
            }
            FiberActorCommand::OnChainTlcRemoveCompleted {
                downstream_channel_id,
                downstream_tlc_id,
                payment_hash,
                reason,
                completion,
            } => {
                let delivered = match completion {
                    OnChainTlcRemoveCompletion::Payer => self
                        .store
                        .get_channel_actor_state(&downstream_channel_id)
                        .is_some_and(|source| {
                            if source.session.remove_effects.iter().any(|(tlc, _)| {
                                tlc.tlc_id == downstream_tlc_id
                                    && tlc.payment_hash == payment_hash
                                    && tlc.removed_reason.as_ref() == Some(&reason)
                            }) {
                                return true;
                            }
                            collect_onchain_payer_failures(&source, &self.store)
                                .iter()
                                .any(|(tlc, _)| {
                                    tlc.tlc_id == downstream_tlc_id
                                        && tlc.payment_hash == payment_hash
                                        && matches!(
                                            tlc.role,
                                            OnChainTimeoutTlcRole::OriginPayer { .. }
                                        )
                                })
                        }),
                    OnChainTlcRemoveCompletion::Forwarded {
                        channel_id: forwarding_channel_id,
                        tlc_id: forwarding_tlc_id,
                        result,
                    } => {
                        state
                            .pending_remove_tlcs
                            .remove(&(forwarding_channel_id, forwarding_tlc_id));

                        match result {
                            Ok(()) | Err(ProcessingChannelError::WaitingTlcAck) => true,
                            Err(err) => {
                                let upstream_state =
                                    self.store.get_channel_actor_state(&forwarding_channel_id);
                                let onchain_outcome_recorded = self
                                    .store
                                    .get_onchain_tlc_settlement(
                                        &forwarding_channel_id,
                                        TLCId::Received(forwarding_tlc_id),
                                        &payment_hash,
                                    )
                                    .is_some();
                                let already_handled_upstream =
                                    upstream_state.as_ref().is_some_and(|channel_state| {
                                        onchain_upstream_relay_already_handled(
                                            channel_state,
                                            forwarding_tlc_id,
                                            &reason,
                                            onchain_outcome_recorded,
                                        )
                                    });
                                if !already_handled_upstream {
                                    // If the upstream channel is force-closed and still waiting
                                    // for on-chain settlement, durably record the preimage and
                                    // re-notify the watchtower on each retry until the upstream
                                    // claim settles.
                                    if let RemoveTlcReason::RemoveTlcFulfill(fulfill) = &reason {
                                        if upstream_state
                                            .as_ref()
                                            .is_some_and(|st| st.is_waiting_onchain_settlement())
                                        {
                                            self.store.insert_preimage(
                                                payment_hash,
                                                fulfill.payment_preimage,
                                            );
                                            myself
                                                .send_message(FiberActorMessage::new_notification(
                                                    NetworkServiceEvent::PreimageCreated(
                                                        payment_hash,
                                                        fulfill.payment_preimage,
                                                    ),
                                                ))
                                                .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                                        }
                                    }
                                    error!(
                                        "Failed to relay on-chain resolved tlc {:?} upstream to channel {:?}: {}; will retry on next maintenance tick",
                                        forwarding_tlc_id, forwarding_channel_id, err
                                    );
                                }
                                already_handled_upstream
                            }
                        }
                    }
                };
                if delivered {
                    self.confirm_onchain_tlc_remove_relay(
                        state,
                        downstream_channel_id,
                        downstream_tlc_id,
                        payment_hash,
                        reason,
                    );
                    // Offline channels must also finish without waiting for a maintenance tick.
                    if !state.channels.contains_key(&downstream_channel_id) {
                        if let Some(mut source) =
                            self.store.get_channel_actor_state(&downstream_channel_id)
                        {
                            Box::pin(self.reconcile_onchain_tlcs_without_live_actor(
                                state,
                                &mut source,
                                now_timestamp_as_millis_u64(),
                                false,
                            ))
                            .await;
                        }
                    }
                }
            }
            _ => unreachable!("unexpected TLC settlement command"),
        }
        Ok(())
    }

    async fn handle_payment_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            FiberActorCommand::SendPaymentOnionPacket(command, reply) => {
                match Box::pin(self.handle_send_onion_packet_command(state, command.clone())).await
                {
                    Ok(Some(admission)) => {
                        // Let the channel acknowledge its durable local ownership without
                        // blocking this actor, which the channel itself may need to call.
                        crate::tasks::spawn(async move {
                            // Even WaitingTlcAck or a rejection completes local handling.
                            // AddTlcResult reports the outcome; do not count it twice here.
                            if admission.await.is_ok() {
                                let _ = reply.send(Ok(()));
                            }
                        });
                    }
                    Ok(None) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(err) => {
                        Box::pin(self.on_add_tlc_result_event(
                            myself,
                            state,
                            PaymentSessionKey {
                                payment_hash: command.payment_hash,
                                upstream_tlc_key: command.upstream_tlc_key,
                            },
                            command.attempt_id,
                            Err((
                                ProcessingChannelError::TlcForwardingError(err.clone()),
                                err.clone(),
                            )),
                            command.previous_tlc,
                        ))
                        .await;
                        let _ = reply.send(Err(err));
                    }
                }
            }
            FiberActorCommand::SendPayment(payment_request, reply) => {
                let (source, hosted_lsp) = {
                    let graph = self.network_graph.read().await;
                    (graph.get_source_pubkey(), graph.hosted_lsp())
                };
                let payment_request = match payment_request.build_send_payment_data_for_payer(
                    state.currency,
                    source,
                    hosted_lsp,
                ) {
                    Ok(payment) => payment,
                    Err(err) => {
                        error!("Failed to build payment from command: {err}");
                        let _ = reply.send(Err(err.to_string()));
                        return Ok(());
                    }
                };

                Box::pin(self.start_payment_with_rpc_reply(state, payment_request, reply)).await;
            }
            FiberActorCommand::SendPaymentWithRouter(payment_request, reply) => {
                let source = self.network_graph.read().await.get_source_pubkey();
                let payment_request =
                    match payment_request.build_send_payment_data(source, state.currency) {
                        Ok(payment) => payment,
                        Err(err) => {
                            error!("Failed to build payment from command: {:?}", err);
                            let _ = reply.send(Err(err.to_string()));
                            return Ok(());
                        }
                    };
                Box::pin(self.start_payment_with_rpc_reply(state, payment_request, reply)).await;
            }
            FiberActorCommand::BuildPaymentRouter(build_payment_router, reply) => {
                match Box::pin(self.on_build_payment_router(build_payment_router)).await {
                    Ok(router) => {
                        let _ = reply.send(Ok(router));
                    }
                    Err(e) => {
                        error!("Failed to build payment router: {:?}", e);
                        let _ = reply.send(Err(e.to_string()));
                    }
                }
            }
            FiberActorCommand::MaybeOpenJitChannel(payment_hash, target) => {
                let network_graph = self.network_graph.clone();
                Box::pin(state.maybe_open_jit_channel(
                    &myself,
                    payment_hash,
                    target,
                    network_graph,
                ))
                .await;
            }
            FiberActorCommand::OpenPlannedJitChannel(
                payment_hash,
                open_channel,
                pre_broadcast_reserve_ckb,
                open_fee_carve_out,
            ) => {
                let network_graph = self.network_graph.clone();
                Box::pin(state.open_planned_jit_channel(
                    &myself,
                    payment_hash,
                    *open_channel,
                    pre_broadcast_reserve_ckb,
                    open_fee_carve_out,
                    network_graph,
                ))
                .await;
            }
            FiberActorCommand::PreBroadcastJitTimeout(channel_id, payment_hash) => {
                state
                    .handle_pre_broadcast_jit_timeout(channel_id, payment_hash)
                    .await;
                state
                    .drain_jit_pumps(&myself, self.network_graph.clone())
                    .await;
            }
            FiberActorCommand::BroadcastPreBroadcastJit(channel_id) => {
                if let Some(record) = state.store.get_pre_broadcast_jit(&channel_id) {
                    if record.broadcast_authorized {
                        state.broadcast_pre_broadcast_jit_record(&record).await;
                    }
                }
            }
            FiberActorCommand::GetJitInvoiceTerms(asset, amount, allow_mpp, reply) => {
                if !state.jit.config().receiver_expects_jit_for_asset(&asset) {
                    let _ = reply.send(Ok(None));
                    return Ok(());
                }
                let err = if asset.is_some() {
                    "JIT liquidity node has not confirmed UDT registration"
                } else {
                    "JIT liquidity node has not confirmed the open fee"
                };
                let usable_balances: Vec<u128> = state
                    .jit
                    .lsp_pubkey()
                    .map(|lsp| {
                        state
                            .peer_channel_index
                            .get_channels(&lsp)
                            .into_iter()
                            .flatten()
                            .filter_map(|channel_id| {
                                let ch = state.store.get_channel_actor_state(&channel_id)?;
                                if ch.funding_udt_type_script == asset
                                    && ch.state == ChannelState::ChannelReady
                                    && !state
                                        .store
                                        .get_jit_reserve_credit(&channel_id)
                                        .is_some_and(|credit| credit.awaiting_funding_confirmation)
                                    && ch.remote_tlc_info.as_ref().is_some_and(|i| i.enabled)
                                {
                                    Some(
                                        ch.get_remote_balance().saturating_sub(
                                            ch.get_received_tlc_balance().unwrap_or(0),
                                        ),
                                    )
                                } else {
                                    None
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let required_amount = amount.max(1);
                let has_ready_channel = if allow_mpp {
                    usable_balances
                        .into_iter()
                        .fold(0u128, u128::saturating_add)
                        >= required_amount
                } else {
                    usable_balances
                        .into_iter()
                        .any(|bal| bal >= required_amount)
                };
                let local_ckb_reserve = reserved_capacity(&state.default_shutdown_script, &None)
                    .map(|cap| cap.as_u64())
                    .unwrap_or(0);
                let receiver_max_amount = state.jit.config().receiver_max_amount(&asset);
                let terms = match state.jit.lsp_terms(&asset) {
                    Some(lsp_terms) => Some(JitInvoiceTerms {
                        open_fee: lsp_terms.open_fee,
                        min_amount: lsp_terms.min_amount.unwrap_or(0),
                        self_funded_reserve: lsp_terms.self_funded_reserve,
                        receiver_pays_open_fee: lsp_terms.receiver_pays_open_fee,
                        has_ready_channel,
                        local_ckb_reserve,
                        local_tlc_min_value: state.tlc_min_value,
                        receiver_max_amount,
                    }),
                    None if has_ready_channel => Some(JitInvoiceTerms {
                        open_fee: 0,
                        min_amount: 0,
                        self_funded_reserve: false,
                        receiver_pays_open_fee: false,
                        has_ready_channel: true,
                        local_ckb_reserve,
                        local_tlc_min_value: state.tlc_min_value,
                        receiver_max_amount,
                    }),
                    None => None,
                };
                let _ = reply.send(terms.map(Some).ok_or_else(|| err.to_string()));
            }
            FiberActorCommand::JitUpstreamTlcRemoved(payment_hash) => {
                if state.jit_payment_depends_on_upstream(payment_hash)
                    && !state.jit_upstream_still_held(payment_hash)
                {
                    state
                        .fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                        .await;
                    state
                        .drain_jit_pumps(&myself, self.network_graph.clone())
                        .await;
                }
            }
            FiberActorCommand::JitOfflineHoldTimeout(payment_hash) => {
                state
                    .handle_jit_offline_hold_timeout(
                        &myself,
                        payment_hash,
                        self.network_graph.clone(),
                    )
                    .await;
            }
            _ => unreachable!("unexpected payment command"),
        }
        Ok(())
    }

    async fn handle_funding_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            FiberActorCommand::UpdateChannelFunding(channel_id, transaction, request) => {
                Box::pin(self.do_update_channel_funding(
                    &myself,
                    state,
                    channel_id,
                    0,
                    transaction,
                    request,
                ))
                .await?;
            }
            FiberActorCommand::SignFundingTx(target, channel_id, funding_tx, partial_witnesses) => {
                debug!(
                    "Received SignFundingTx request for transaction {:?} (has_partial_witnesses={})",
                    &funding_tx,
                    partial_witnesses.is_some()
                );
                Box::pin(self.do_sign_funding_tx(
                    &myself,
                    state,
                    channel_id,
                    0,
                    target,
                    funding_tx,
                    partial_witnesses,
                ))
                .await?;
            }
            FiberActorCommand::RetryUpdateChannelFunding(
                channel_id,
                transaction,
                request,
                retry_count,
            ) => {
                Box::pin(self.do_update_channel_funding(
                    &myself,
                    state,
                    channel_id,
                    retry_count,
                    transaction,
                    request,
                ))
                .await?;
            }
            FiberActorCommand::RetrySignFundingTx(
                target,
                channel_id,
                funding_tx,
                partial_witnesses,
                retry_count,
            ) => {
                Box::pin(self.do_sign_funding_tx(
                    &myself,
                    state,
                    channel_id,
                    retry_count,
                    target,
                    funding_tx,
                    partial_witnesses,
                ))
                .await?;
            }
            FiberActorCommand::OpenTenantChannel {
                command,
                admission_error,
                reply,
            } => {
                let outcome = Box::pin(Self::open_tenant_channel_inner(
                    state,
                    command,
                    admission_error,
                    &reply,
                ))
                .await;
                match outcome {
                    Ok((Some(result), reply_key)) => {
                        state.reply_tenant_opening(reply_key, Ok(result.clone()));
                        state.reply_tenant_opening(result.channel_id.into(), Ok(result.clone()));
                        let _ = reply.send(Ok(result));
                    }
                    Ok((None, reply_key)) => {
                        let replies = state
                            .pending_tenant_opening_replies
                            .entry(reply_key)
                            .or_default();
                        replies.retain(|reply| !reply.is_closed());
                        replies.push(reply);
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            FiberActorCommand::OpenChannelWithExternalFunding(open_channel, reply) => {
                debug!(
                    "OpenChannelWithExternalFunding request: pubkey={:?}, funding_amount={:?}",
                    open_channel.pubkey, open_channel.funding_amount
                );
                match Box::pin(state.create_outbound_channel_with_external_funding(open_channel))
                    .await
                {
                    Ok((_channel_actor, temp_channel_id)) => {
                        state
                            .pending_external_funding_replies
                            .insert(temp_channel_id, reply);
                        debug!(
                            "Stored pending reply for external funding channel {:?}",
                            temp_channel_id
                        );
                    }
                    Err(err) => {
                        error!("Failed to create channel with external funding: {:?}", err);
                        let _ = reply.send(Err(err.to_string()));
                    }
                }
            }
            FiberActorCommand::SubmitSignedFundingTx {
                channel_id,
                signed_tx,
                reply,
            } => {
                debug!(
                    "SubmitSignedFundingTx request: channel_id={:?}, tx_hash={:?}",
                    channel_id,
                    signed_tx.calc_tx_hash()
                );

                if !state.channels.contains_key(&channel_id) {
                    let Some(channel_state) = state.store.get_channel_actor_state(&channel_id)
                    else {
                        let err = Error::ChannelNotFound(channel_id);
                        error!(
                            "Failed to send SubmitExternalFundingTx command to channel {:?}: {:?}",
                            channel_id, err
                        );
                        let _ = reply.send(Err(err.to_string()));
                        return Ok(());
                    };

                    if channel_state.is_closed() {
                        let err = Error::ChannelError(ProcessingChannelError::InvalidState(
                            format!("Channel {:x} is already closed", &channel_id),
                        ));
                        error!(
                            "Failed to restore channel {:?} for SubmitExternalFundingTx: {:?}",
                            channel_id, err
                        );
                        let _ = reply.send(Err(err.to_string()));
                        return Ok(());
                    }

                    if let Err(err) = Box::pin(
                        state
                            .restore_offline_channel(channel_state.get_remote_pubkey(), channel_id),
                    )
                    .await
                    {
                        error!(
                            "Failed to restore channel {:?} for SubmitExternalFundingTx: {:?}",
                            channel_id, err
                        );
                        let _ = reply.send(Err(err.to_string()));
                        return Ok(());
                    }
                }

                if let Err(e) = Box::pin(state.send_command_to_channel(
                    channel_id,
                    ChannelCommand::SubmitExternalFundingTx(signed_tx, reply),
                ))
                .await
                {
                    error!(
                        "Failed to send SubmitExternalFundingTx command to channel {:?}: {:?}",
                        channel_id, e
                    );
                }
            }
            _ => unreachable!("unexpected funding command"),
        }
        Ok(())
    }

    async fn open_tenant_channel_inner(
        state: &mut FiberActorState<S, C>,
        command: OpenChannelWithExternalFundingCommand,
        admission_error: Option<String>,
        reply: &RpcReplyPort<
            Result<fiber_json_types::OpenChannelWithExternalFundingResult, String>,
        >,
    ) -> Result<
        (
            Option<fiber_json_types::OpenChannelWithExternalFundingResult>,
            Hash256,
        ),
        String,
    > {
        let signer = command
            .external_channel_signer
            .as_ref()
            .ok_or_else(|| "tenant requires external signer".to_string())?;
        let key = signer.base_public_keys.tlc_base_key;
        let temp_id = derive_temp_channel_id_from_tlc_key(&key);
        let command_value = serde_json::to_value(&command).map_err(|e| e.to_string())?;

        let existing = state
            .store
            .get_tenant_channel_opening(&temp_id)
            .or_else(|| {
                state
                    .store
                    .list_tenant_channel_openings()
                    .into_iter()
                    .find(|opening| {
                        opening
                            .command
                            .external_channel_signer
                            .as_ref()
                            .is_some_and(|signer| signer.base_public_keys.tlc_base_key == key)
                    })
            });

        if let Some(mut opening) = existing {
            state.reconcile_split_tenant_opening(&mut opening);
            let channel_state = state.store.get_channel_actor_state(&opening.channel_id);
            let open_record = state.store.get_channel_open_record(&opening.channel_id);
            let has_live_channel = state.channels.contains_key(&opening.channel_id);
            let open_record_ready = open_record
                .as_ref()
                .is_some_and(|record| record.status == ChannelOpeningStatus::ChannelReady);
            let open_record_failed = open_record
                .as_ref()
                .is_some_and(|record| record.status == ChannelOpeningStatus::Failed);
            let orphaned = opening.result.is_none()
                && channel_state.is_none()
                && !has_live_channel
                && !open_record_ready;
            // A restored channel still in NegotiatingFunding before an unsigned funding tx was
            // persisted can never recover on reestablish (reestablish_v2 always aborts it).
            // Once moved off `temp_id`, clean it up immediately so a retry does not strand or
            // race with the abort event.
            let stale_pre_funding = opening.result.is_none()
                && opening.channel_id != temp_id
                && channel_state.as_ref().is_some_and(|channel| {
                    channel.reestablishing
                        && channel.external_funding.is_none()
                        && matches!(
                            channel.state,
                            ChannelState::NegotiatingFunding(flags)
                                if !flags.contains(NegotiatingFundingFlags::AWAITING_EXTERNAL_FUNDING)
                        )
                        && channel.session.outgoing.is_none()
                        && channel.session.incoming.is_none()
                        && channel.session.pending_incoming.is_none()
                });
            let failed = opening.terminated || open_record_failed || orphaned || stale_pre_funding;
            if !failed {
                if serde_json::to_value(&opening.command).map_err(|e| e.to_string())?
                    != command_value
                {
                    return Err(
                        "tenant already has a different channel opening for this signer"
                            .to_string(),
                    );
                }
                if open_record_ready {
                    return Err("tenant channel is already open".to_string());
                }
                if opening.result.is_none() {
                    if let Some(channel) = &channel_state {
                        if let Some(external) = &channel.external_funding {
                            if !external.signed_submitted {
                                let result = channel
                                    .tenant_opening_result(external.unsigned_funding_tx.clone())?;
                                opening.result = Some(result);
                                state.store.put_tenant_channel_opening(opening.clone());
                            }
                        }
                    }
                }
                return Ok((opening.result, opening.channel_id));
            }
            if stale_pre_funding {
                if let Some(actor) = state.channels.remove(&opening.channel_id) {
                    let _ = actor.send_message(ChannelActorMessage::Event(ChannelEvent::Stop(
                        StopReason::AbortFunding,
                    )));
                    // Keep the persisted channel state until `ChannelActor` finishes handling
                    // `Stop(AbortFunding)` and emits `ChannelActorStopped`, which deletes the
                    // record via `on_channel_actor_stopped`. Deleting here would race with
                    // `ChannelActor`'s final `Closed(FUNDING_ABORTED)` write and leave a
                    // mutable-only record without its immutable half.
                } else {
                    if let Some(channel) = &channel_state {
                        state
                            .peer_channel_index
                            .remove_channel(&channel.remote_pubkey, &opening.channel_id);
                    }
                    state
                        .channels_funding_lock_script_cache
                        .remove(&opening.channel_id);
                    state
                        .pending_external_funding_replies
                        .remove(&opening.channel_id);
                    let signing_update = state.signing_events.prepare_removed(opening.channel_id);
                    state.store.delete_channel_actor_state(&opening.channel_id);
                    signing_update.publish();
                }
            }
            if let Some(mut record) = open_record {
                if record.status != ChannelOpeningStatus::ChannelReady
                    && record.status != ChannelOpeningStatus::Failed
                {
                    record.fail(format!(
                        "[Channel {}] Tenant channel opening interrupted before funding",
                        opening.channel_id
                    ));
                    state.store.insert_channel_open_record(record);
                }
            }
            state.reply_tenant_opening(
                opening.channel_id,
                Err("tenant channel opening terminated".into()),
            );
            state
                .store
                .delete_tenant_channel_opening(&opening.channel_id);
            if opening.channel_id != temp_id {
                state.store.delete_tenant_channel_opening(&temp_id);
            }
        }

        if state
            .store
            .get_channel_open_record(&temp_id)
            .is_some_and(|record| record.status != ChannelOpeningStatus::Failed)
        {
            return Err("tenant channel is already open".to_string());
        }

        if let Some(error) = admission_error {
            return Err(error);
        }

        // If the RPC caller disconnected/cancelled while this command was queued, its
        // watchtower quota reservation guard has already dropped; abort before persisting
        // a brand-new opening or spawning a channel actor.
        if reply.is_closed() {
            return Err("tenant channel opening cancelled by caller".to_string());
        }

        state
            .store
            .put_tenant_channel_opening(super::channel::TenantChannelOpening {
                command: command.clone(),
                channel_id: temp_id,
                result: None,
                terminated: false,
            });
        match Box::pin(state.create_outbound_channel_with_external_funding(command)).await {
            Ok((_, id)) => {
                let (sender, _receiver) = tokio::sync::oneshot::channel();
                state
                    .pending_external_funding_replies
                    .insert(id, sender.into());
                Ok((None, temp_id))
            }
            Err(error) => {
                state.store.delete_tenant_channel_opening(&temp_id);
                Err(error.to_string())
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn handle_trampoline_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        command: FiberActorCommand,
    ) -> crate::Result<()> {
        match command {
            FiberActorCommand::CompleteTrampolineAdmission { request, decision } => {
                let payment_hash = request.payment_hash;
                let previous_tlc = request.previous_tlc;
                if let Err(error) =
                    Box::pin(self.complete_trampoline_admission(state, request, decision)).await
                {
                    Box::pin(self.on_add_tlc_result_event(
                        myself,
                        state,
                        PaymentSessionKey {
                            payment_hash,
                            upstream_tlc_key: None,
                        },
                        None,
                        Err((
                            ProcessingChannelError::TlcForwardingError(error.clone()),
                            error,
                        )),
                        Some(previous_tlc),
                    ))
                    .await;
                }
            }
            FiberActorCommand::DispatchBufferedTrampoline { request, reply } => {
                let key = request.hosted_session_key();
                if let Some(session) = self.store.get_payment_session(key) {
                    if session.status != PaymentStatus::Failed {
                        if !session.status.is_final() && !state.inflight_payments.contains_key(&key)
                        {
                            Box::pin(self.resume_payment_actor_and_send_command(
                                myself.clone(),
                                state,
                                key,
                                PaymentActorMessage::RetrySendPayment(None),
                            ))
                            .await;
                        }
                        let _ = reply.send(Ok(()));
                        return Ok(());
                    }
                }
                match buffered_trampoline_request_status(&state.store, &request) {
                    BufferedTrampolineUpstreamStatus::Pending => {}
                    BufferedTrampolineUpstreamStatus::Removed => {
                        let _ = reply.send(Err(DeliveryDispatchError::Permanent {
                            reason: "upstream TLC no longer backs hosted delivery".to_string(),
                            error_code: TlcErrorCode::TemporaryNodeFailure,
                        }));
                        return Ok(());
                    }
                    BufferedTrampolineUpstreamStatus::Unknown => {
                        let _ = reply.send(Err(DeliveryDispatchError::Temporary {
                            reason: "cannot verify hosted delivery upstream TLC".to_string(),
                        }));
                        return Ok(());
                    }
                }
                let upstream_tlc_key = request.hosted_session_key().upstream_tlc_key;
                match Box::pin(self.try_dispatch_trampoline_payment(
                    state,
                    request,
                    upstream_tlc_key,
                ))
                .await
                {
                    Ok(receiver) => {
                        crate::tasks::spawn(async move {
                            let result = match receiver.await {
                                Ok(result) => result.map(|_| ()).map_err(|error| {
                                    DeliveryDispatchError::Temporary {
                                        reason: error.message,
                                    }
                                }),
                                Err(error) => Err(DeliveryDispatchError::Temporary {
                                    reason: format!(
                                        "payment actor dropped its startup reply: {error}"
                                    ),
                                }),
                            };
                            let _ = reply.send(result);
                        });
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                }
            }
            FiberActorCommand::ReconcileBufferedTrampolineSettlement { session_key, reply } => {
                let result = match state.store.get_payment_session(session_key) {
                    Some(session) if session.status.is_final() => {
                        match Box::pin(state.settle_trampoline_payment(&session, None, None)).await
                        {
                            Ok(true) => Ok(()),
                            Ok(false) => Err(format!(
                                "upstream trampoline settlement dispatched for {session_key}; awaiting channel persistence"
                            )),
                            Err(err) => Err(err),
                        }
                    }
                    Some(_) => Err(format!(
                        "hosted payment {session_key} is not ready for upstream settlement"
                    )),
                    None => Err(format!("hosted payment {session_key} does not exist")),
                };
                let _ = reply.send(result);
            }
            FiberActorCommand::FailBufferedTrampoline {
                request,
                reason,
                error_code,
                reply,
            } => {
                let delivery_port = state.delivery_port.clone();
                let result = Box::pin(self.fail_buffered_trampoline(
                    state,
                    delivery_port,
                    request,
                    reason,
                    error_code,
                ))
                .await;
                let _ = reply.send(result);
            }
            FiberActorCommand::SettleLspPaymentOutcome {
                session,
                last_error_packet,
            } => {
                let session_key = session.session_key();
                if let Some(current) = state.store.get_payment_session(session_key) {
                    if current.created_at == session.created_at
                        && current.last_updated_at == session.last_updated_at
                        && current.status == session.status
                        && current.last_error == session.last_error
                        && current.last_error_code == session.last_error_code
                        && current
                            .request
                            .trampoline_context
                            .as_ref()
                            .map(|c| &c.previous_tlcs)
                            == session
                                .request
                                .trampoline_context
                                .as_ref()
                                .map(|c| &c.previous_tlcs)
                    {
                        Box::pin(
                            state.settle_payment_outcome(&current, last_error_packet.as_ref()),
                        )
                        .await;
                    }
                }
            }
            _ => unreachable!("unexpected trampoline command"),
        }
        Ok(())
    }

    fn forward_remove_tlc_to_channel<F>(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        channel_id: Hash256,
        remove_tlc_command: RemoveTlcCommand,
        completion: F,
    ) where
        F: Fn(Result<(), ProcessingChannelError>) -> FiberActorCommand + Clone + Send + 'static,
    {
        let tlc_id = remove_tlc_command.id;
        let remove_kind = match &remove_tlc_command.reason {
            RemoveTlcReason::RemoveTlcFail(_) => PendingRemoveTlcKind::Fail,
            RemoveTlcReason::RemoveTlcFulfill(_) => PendingRemoveTlcKind::Fulfill,
        };
        if state
            .pending_remove_tlcs
            .contains_key(&(channel_id, tlc_id))
        {
            return;
        }
        state
            .pending_remove_tlcs
            .insert((channel_id, tlc_id), remove_kind);

        let Some(channel_actor) = state.channels.get(&channel_id).cloned() else {
            let result = if state.queue_retryable_remove_tlc(channel_id, &remove_tlc_command) {
                Ok(())
            } else {
                Err(ProcessingChannelError::InvalidState(format!(
                    "Channel {channel_id:?} not found"
                )))
            };
            let _ = myself.send_message(FiberActorMessage::new_command(completion(result)));
            return;
        };

        let forward_target = myself.clone();
        ractor::concurrency::spawn(async move {
            let completion_for_result = completion.clone();
            let result = ractor::call_t!(
                channel_actor,
                |reply| ChannelActorMessage::Command(ChannelCommand::RemoveTlc(
                    remove_tlc_command,
                    reply,
                )),
                DEFAULT_CHAIN_ACTOR_TIMEOUT
            );
            match result {
                Ok(result) => {
                    let _ = forward_target.send_message(FiberActorMessage::new_command(
                        completion_for_result(result),
                    ));
                }
                Err(err) => {
                    let _ = myself.send_message(FiberActorMessage::new_command(completion(Err(
                        ProcessingChannelError::InvalidState(format!(
                            "RemoveTlc reply dropped for channel {channel_id:?}: {err}"
                        )),
                    ))));
                }
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_onchain_tlc_remove_upstream(
        &self,
        myself: FiberActorRef,
        network_state: &mut FiberActorState<S, C>,
        downstream_channel_id: Hash256,
        downstream_tlc_id: TLCId,
        forwarding_channel_id: Hash256,
        forwarding_tlc_id: u64,
        payment_hash: Hash256,
        reason: RemoveTlcReason,
    ) {
        let reason_for_result = reason.clone();
        self.forward_remove_tlc_to_channel(
            myself,
            network_state,
            forwarding_channel_id,
            RemoveTlcCommand {
                id: forwarding_tlc_id,
                reason,
            },
            move |result| FiberActorCommand::OnChainTlcRemoveCompleted {
                downstream_channel_id,
                downstream_tlc_id,
                payment_hash,
                reason: reason_for_result.clone(),
                completion: OnChainTlcRemoveCompletion::Forwarded {
                    channel_id: forwarding_channel_id,
                    tlc_id: forwarding_tlc_id,
                    result,
                },
            },
        );
    }

    fn confirm_onchain_tlc_remove_relay(
        &self,
        state: &mut FiberActorState<S, C>,
        downstream_channel_id: Hash256,
        downstream_tlc_id: TLCId,
        payment_hash: Hash256,
        reason: RemoveTlcReason,
    ) {
        let Some(session_key) = self
            .store
            .get_channel_actor_state(&downstream_channel_id)
            .and_then(|source| {
                source
                    .session
                    .remove_effects
                    .iter()
                    .map(|(tlc, _)| tlc)
                    .chain(source.tlc_state.all_tlcs())
                    .find(|tlc| tlc.tlc_id == downstream_tlc_id && tlc.payment_hash == payment_hash)
                    .map(|tlc| tlc.session_key())
            })
        else {
            return;
        };
        if self
            .store
            .get_channel_actor_state(&downstream_channel_id)
            .is_some_and(|source| {
                let session = &source.session;
                !session.remove_effects.iter().any(|(tlc, _)| {
                    tlc.tlc_id == downstream_tlc_id && tlc.payment_hash == payment_hash
                }) && source.tlc_state.get(&downstream_tlc_id).is_none()
            })
        {
            // A duplicate receipt for a drained V2 outbox is a no-op, including
            // preimage lifecycle effects. On-chain sources retain their TLC record.
            return;
        }
        // A forwarded failure has been wrapped for the upstream hop. Receipt
        // identity is the downstream TLC; acknowledge its original stored reason.
        let reason = self
            .store
            .get_channel_actor_state(&downstream_channel_id)
            .and_then(|source| {
                let session = &source.session;
                session
                    .remove_effects
                    .iter()
                    .find(|(tlc, _)| {
                        tlc.tlc_id == downstream_tlc_id && tlc.payment_hash == payment_hash
                    })
                    .and_then(|(tlc, _)| tlc.removed_reason.clone())
            })
            .unwrap_or(reason);
        if let RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }) = &reason {
            self.store.insert_preimage(payment_hash, *payment_preimage);
        }
        let mut confirmed_to_live_actor = false;
        if let Some(actor) = state.channels.get(&downstream_channel_id) {
            confirmed_to_live_actor = actor
                .send_message(ChannelActorMessage::Event(
                    ChannelEvent::OnChainTlcRelayConfirmed(downstream_tlc_id, reason.clone()),
                ))
                .is_ok();
        }
        if !confirmed_to_live_actor {
            if let Some(mut channel_state) =
                self.store.get_channel_actor_state(&downstream_channel_id)
            {
                {
                    let session = &mut channel_state.session;
                    let before = session.remove_effects.len();
                    session.remove_effects.retain(|(tlc, _)| {
                        tlc.tlc_id != downstream_tlc_id || tlc.payment_hash != payment_hash
                    });
                    if session.remove_effects.len() != before {
                        self.store.insert_channel_actor_state(channel_state);
                        let _ = state.network.send_message(FiberActorMessage::new_command(
                            FiberActorCommand::PaymentTlcUpdated(session_key),
                        ));
                        // Receipt completes delivery, not the source's balance
                        // transition. A crash before source application leaves a
                        // TLC which must still be applied once on actor restore.
                        return;
                    }
                }
                if let TLCId::Offered(id) = downstream_tlc_id {
                    if channel_state
                        .tlc_state
                        .get(&downstream_tlc_id)
                        .is_some_and(|tlc| tlc.removed_reason.is_none())
                    {
                        channel_state
                            .tlc_state
                            .set_offered_tlc_removed(id, reason.clone());
                    }
                    if let Some(tlc) = channel_state.tlc_state.get_mut(&downstream_tlc_id) {
                        if tlc.removed_confirmed_at.is_none()
                            && !tlc.applied_flags.contains(AppliedFlags::REMOVE)
                        {
                            // The delivered chain outcome supersedes an uncommitted peer reason.
                            tlc.removed_reason = Some(reason);
                        }
                        // Persist relay completion even when a peer fulfill already set the
                        // removal reason before the channel closed.
                        tlc.applied_flags.insert(AppliedFlags::REMOVE);
                        let signing_update = self.signing_events.prepare(&channel_state);
                        self.store.insert_channel_actor_state(channel_state);
                        signing_update.publish();
                        let _ = state.network.send_message(FiberActorMessage::new_command(
                            FiberActorCommand::PaymentTlcUpdated(session_key),
                        ));
                    }
                }
            }
        }
    }

    /// Start relaying an on-chain resolved downstream TLC upstream. The completion message marks
    /// the downstream TLC removed only after the upstream delivery is durable.
    fn relay_onchain_tlc_remove_upstream(
        &self,
        network_state: &mut FiberActorState<S, C>,
        channel_state: &ChannelActorState,
        relay: OnChainTlcRemoveRelay,
    ) -> bool {
        let network = network_state.network.clone();
        self.forward_onchain_tlc_remove_upstream(
            network,
            network_state,
            channel_state.get_id(),
            relay.downstream_tlc_id,
            relay.forwarding_channel_id,
            relay.forwarding_tlc_id,
            relay.payment_hash,
            relay.reason,
        );
        false
    }

    fn already_fulfilled_onchain_invoice_hashes(
        &self,
        actor_state: &ChannelActorState,
    ) -> HashSet<Hash256> {
        let channel_id = actor_state.get_id();
        actor_state
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .filter_map(|tlc| {
                let Some(RemoveTlcReason::RemoveTlcFulfill(fulfill)) = &tlc.removed_reason else {
                    return None;
                };
                let preimage = onchain_fulfilled_preimage(&channel_id, &self.store, tlc)?;
                if preimage != fulfill.payment_preimage {
                    warn!(
                        "Skipping already-fulfilled TLC {:?} in channel {:?}: local preimage does not match on-chain preimage",
                        tlc.tlc_id, channel_id
                    );
                    return None;
                }
                if self.store.get_invoice_status(&tlc.payment_hash) == Some(CkbInvoiceStatus::Paid)
                {
                    return None;
                }
                Some(tlc.payment_hash)
            })
            .collect()
    }

    /// Reconcile on-chain resolved TLCs for a force-closed channel without a live actor.
    /// When `mark_settlement_confirmed` is set, this also records the settlement confirmation.
    /// Once all on-chain TLCs are resolved, this clears the waiting flags and finalizes the
    /// closed channel state.
    async fn reconcile_onchain_tlcs_without_live_actor(
        &self,
        state: &mut FiberActorState<S, C>,
        actor_state: &mut ChannelActorState,
        now: u64,
        mark_settlement_confirmed: bool,
    ) {
        let channel_id = actor_state.get_id();
        let mut settlement_state_changed = false;
        // Snapshot before newly discovered TLCs are marked removed below, so each payer effect is
        // applied at most once per reconciliation pass.
        let confirmed_payer_tlcs = collect_onchain_confirmed_payer_tlcs(actor_state, &self.store);
        let mut payer_effects_applied = true;

        // Settlement-completed events are the durable chain signal that the channel close
        // transaction has finished. Record that signal first, then let the normal reconciliation
        // pass decide whether all TLC-level outcomes are known yet.
        if mark_settlement_confirmed {
            let ChannelState::Closed(mut flags) = actor_state.state else {
                return;
            };
            if !flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT) {
                return;
            }
            if !flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED) {
                flags.insert(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED);
                actor_state.state = ChannelState::Closed(flags);
                settlement_state_changed = true;
            }
        }

        let delay_epoch =
            EpochNumberWithFraction::from_full_value(actor_state.commitment_delay_epoch);
        let expect_expiry = now.saturating_add(tlc_expiry_delay(&delay_epoch));
        let mut actor_state_changed = false;
        let mut updated_payments = HashSet::new();

        // Resolve offered TLCs that have timed out on chain. Forwarded TLCs must first relay a
        // matching failure upstream; origin-payer TLCs can notify the local payment state directly.
        let expired_tlcs =
            collect_onchain_timeout_settled_tlcs(actor_state, &self.store, expect_expiry);
        for tlc in expired_tlcs {
            let reason = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                TlcErr::new(TlcErrorCode::ExpiryTooSoon),
                &tlc.shared_secret,
            ));
            match tlc.role {
                OnChainTimeoutTlcRole::Forwarded {
                    forwarding_channel_id,
                    forwarding_tlc_id,
                } => {
                    actor_state_changed |= self.relay_onchain_tlc_remove_upstream(
                        state,
                        actor_state,
                        OnChainTlcRemoveRelay {
                            downstream_tlc_id: tlc.tlc_id,
                            forwarding_channel_id,
                            forwarding_tlc_id,
                            payment_hash: tlc.payment_hash,
                            reason,
                        },
                    );
                }
                OnChainTimeoutTlcRole::OriginPayer { attempt_id } => {
                    state
                        .network
                        .send_message(FiberActorMessage::new_event(
                            FiberActorEvent::TlcRemoveReceived(
                                tlc.session_key(),
                                attempt_id,
                                reason.clone(),
                                Some((channel_id, tlc.tlc_id)),
                            ),
                        ))
                        .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                    payer_effects_applied = false;
                }
            }
        }

        // Resolve fulfilled TLCs only from confirmed channel-scoped on-chain settlement records,
        // plus offered TLCs whose off-chain fulfillment was already folded into the confirmed
        // commitment balances before `AppliedFlags::REMOVE` was applied.
        // Forwarded offered TLCs relay upstream before the downstream channel is marked removed;
        // source payments and payee invoices are completed locally.
        let mut fulfilled = collect_onchain_fulfilled_tlcs(actor_state, &self.store);
        for tlc in collect_onchain_excluded_fulfilled_tlcs(actor_state, &self.store) {
            if !fulfilled
                .iter()
                .any(|existing| existing.tlc_id == tlc.tlc_id)
            {
                fulfilled.push(tlc);
            }
        }
        let mut invoice_hashes = Vec::new();
        for tlc in fulfilled {
            match tlc.tlc_id {
                TLCId::Offered(id) => {
                    let fulfill = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                        payment_preimage: tlc.preimage,
                    });
                    if let Some((forwarding_channel_id, forwarding_tlc_id)) = tlc.forwarding_tlc {
                        actor_state_changed |= self.relay_onchain_tlc_remove_upstream(
                            state,
                            actor_state,
                            OnChainTlcRemoveRelay {
                                downstream_tlc_id: tlc.tlc_id,
                                forwarding_channel_id,
                                forwarding_tlc_id,
                                payment_hash: tlc.payment_hash,
                                reason: fulfill,
                            },
                        );
                        payer_effects_applied = false;
                    } else {
                        self.store.insert_preimage(tlc.payment_hash, tlc.preimage);
                        if actor_state
                            .tlc_state
                            .get(&tlc.tlc_id)
                            .is_some_and(|existing| existing.removed_reason.is_none())
                        {
                            actor_state
                                .tlc_state
                                .set_offered_tlc_removed(id, fulfill.clone());
                            actor_state_changed = true;
                        }
                        if let Some(attempt_id) = tlc.attempt_id {
                            updated_payments.insert(tlc.session_key());
                            if let Err(err) = self
                                .reconcile_onchain_payer_tlc(
                                    state,
                                    channel_id,
                                    tlc.tlc_id,
                                    tlc.payment_hash,
                                    attempt_id,
                                    tlc.preimage,
                                )
                                .await
                            {
                                warn!(
                                    "Will retry payer reconciliation for TLC {:?} in channel {:?}: {}",
                                    tlc.tlc_id, channel_id, err
                                );
                                payer_effects_applied = false;
                            } else if confirm_onchain_payer_fulfill(
                                actor_state,
                                OnChainConfirmedPayerTlc {
                                    upstream_tlc_key: tlc.upstream_tlc_key,
                                    tlc_id: tlc.tlc_id,
                                    payment_hash: tlc.payment_hash,
                                    attempt_id,
                                    preimage: tlc.preimage,
                                },
                            ) {
                                actor_state_changed = true;
                            }
                        } else if let Some(existing) = actor_state.tlc_state.get_mut(&tlc.tlc_id) {
                            if !existing.applied_flags.contains(AppliedFlags::REMOVE) {
                                existing.applied_flags.insert(AppliedFlags::REMOVE);
                                actor_state_changed = true;
                            }
                        }
                    }
                }
                TLCId::Received(id) => {
                    let fulfill = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                        payment_preimage: tlc.preimage,
                    });
                    self.store.insert_preimage(tlc.payment_hash, tlc.preimage);
                    actor_state.tlc_state.set_received_tlc_removed(id, fulfill);
                    self.store
                        .remove_payment_hold_tlc(&tlc.payment_hash, &channel_id, id);
                    invoice_hashes.push(tlc.payment_hash);
                    actor_state_changed = true;
                }
            }
        }
        for tlc in confirmed_payer_tlcs {
            if let Err(err) = self
                .reconcile_onchain_payer_tlc(
                    state,
                    channel_id,
                    tlc.tlc_id,
                    tlc.payment_hash,
                    tlc.attempt_id,
                    tlc.preimage,
                )
                .await
            {
                warn!(
                    "Will retry payer reconciliation for TLC {:?} in channel {:?}: {}",
                    tlc.tlc_id, channel_id, err
                );
                payer_effects_applied = false;
            } else if confirm_onchain_payer_fulfill(actor_state, tlc) {
                self.store.insert_preimage(tlc.payment_hash, tlc.preimage);
                actor_state_changed = true;
                updated_payments.insert(tlc.session_key());
            }
        }
        invoice_hashes.extend(self.already_fulfilled_onchain_invoice_hashes(actor_state));

        // Received TLCs that timed out on chain are terminal for the payee side: remove the hold
        // record and advance any unfulfillable Received manual hold invoice to Expired.
        let mut timed_out_received_hashes = HashSet::new();
        for tlc in collect_onchain_received_timeout_settled_tlcs(actor_state, &self.store) {
            let tlc_id = TLCId::Received(tlc.tlc_id);
            let payment_hash = if actor_state
                .tlc_state
                .get(&tlc_id)
                .is_some_and(|existing| existing.removed_reason.is_none())
            {
                let reason = RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                    TlcErr::new(TlcErrorCode::ExpiryTooSoon),
                    &NO_SHARED_SECRET,
                ));
                actor_state
                    .tlc_state
                    .set_received_tlc_removed(tlc.tlc_id, reason)
            } else if let Some(existing) = actor_state.tlc_state.get(&tlc_id) {
                existing.payment_hash
            } else {
                continue;
            };
            if let Some(existing) = actor_state.tlc_state.get_mut(&tlc_id) {
                existing.applied_flags.insert(AppliedFlags::REMOVE);
            }
            self.store
                .remove_payment_hold_tlc(&payment_hash, &channel_id, tlc.tlc_id);
            timed_out_received_hashes.insert(payment_hash);
            actor_state_changed = true;
        }

        for tlc in collect_onchain_excluded_tlcs(actor_state, &self.store) {
            let session_key = tlc.session_key();
            let reason = tlc.remove_reason(TlcErrorCode::PermanentChannelFailure);
            match tlc.role {
                OnChainTimeoutTlcRole::Forwarded {
                    forwarding_channel_id,
                    forwarding_tlc_id,
                } => {
                    self.relay_onchain_tlc_remove_upstream(
                        state,
                        actor_state,
                        OnChainTlcRemoveRelay {
                            downstream_tlc_id: tlc.tlc_id,
                            forwarding_channel_id,
                            forwarding_tlc_id,
                            payment_hash: tlc.payment_hash,
                            reason,
                        },
                    );
                    payer_effects_applied = false;
                }
                OnChainTimeoutTlcRole::OriginPayer { attempt_id } => {
                    state
                        .network
                        .send_message(FiberActorMessage::new_event(
                            FiberActorEvent::TlcRemoveReceived(
                                session_key,
                                attempt_id,
                                reason,
                                Some((channel_id, tlc.tlc_id)),
                            ),
                        ))
                        .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                    payer_effects_applied = false;
                }
            }
        }

        // Persist channel TLC mutations before running invoice side effects. This keeps the
        // no-live-actor path aligned with the live RemoveTlc ack ordering: channel state is durable
        // before higher-level payment or invoice notifications are emitted.
        if actor_state_changed {
            let signing_update = self.signing_events.prepare(actor_state);
            self.store.insert_channel_actor_state(actor_state.clone());
            signing_update.publish();
            if let Some(ref store_actor) = state.store_actor {
                if let Err(err) = store_actor.cast(StoreActorMessage::RequestBackup) {
                    error!(
                        "Failed to request store backup after on-chain TLC reconciliation: {err}"
                    );
                }
            }
            settlement_state_changed = false;
        }
        for payment_hash in invoice_hashes {
            self.settle_onchain_fulfilled_invoice(payment_hash);
        }
        let _ = timed_out_received_hashes;

        // Keep waiting while any TLC outcome is still unknown. Once the settlement was confirmed
        // and every TLC is terminal, clear the close flags and drop the funding-script cache entry.
        if !payer_effects_applied
            || has_unresolved_onchain_tlcs(actor_state, &self.store)
            || actor_state.has_pending_tlc_delivery()
        {
            if mark_settlement_confirmed {
                info!(
                    "Channel {channel_id:?} on-chain reconciliation incomplete; CheckChannels will retry"
                );
            }
        } else if let ChannelState::Closed(mut flags) = actor_state.state {
            if flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED) {
                for tlc in &mut actor_state.tlc_state.received_tlcs.tlcs {
                    if tlc.forwarding_tlc.is_none()
                        && !tlc.applied_flags.contains(AppliedFlags::REMOVE)
                        && !matches!(
                            tlc.removed_reason,
                            Some(RemoveTlcReason::RemoveTlcFulfill(_))
                        )
                    {
                        if let TLCId::Received(id) = tlc.tlc_id {
                            self.store
                                .remove_payment_hold_tlc(&tlc.payment_hash, &channel_id, id);
                        }
                        tlc.applied_flags.insert(AppliedFlags::REMOVE);
                    }
                }
                flags.remove(
                    CloseFlags::WAITING_ONCHAIN_SETTLEMENT
                        | CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED,
                );
                actor_state.state = ChannelState::Closed(flags);
                let signing_update = self.signing_events.prepare(actor_state);
                self.store.insert_channel_actor_state(actor_state.clone());
                signing_update.publish();
                self.store.delete_shutdown_settlement_record(&channel_id);
                if let Some(ref store_actor) = state.store_actor {
                    if let Err(err) = store_actor.cast(StoreActorMessage::RequestBackup) {
                        error!("Failed to request store backup after on-chain settlement finalization: {err}");
                    }
                }
                settlement_state_changed = false;
                state.channels_funding_lock_script_cache.remove(&channel_id);
                info!("Channel {channel_id:?} on-chain settlement completed without a live actor");
            }
        }

        if settlement_state_changed {
            let signing_update = self.signing_events.prepare(actor_state);
            self.store.insert_channel_actor_state(actor_state.clone());
            signing_update.publish();
            if let Some(ref store_actor) = state.store_actor {
                if let Err(err) = store_actor.cast(StoreActorMessage::RequestBackup) {
                    error!("Failed to request store backup after on-chain settlement finalization: {err}");
                }
            }
        }
        // As in the live-channel path, wake the payer only after ownership changes
        // are durable. Its reconciliation reply preceded this channel write.
        for session_key in updated_payments {
            let _ = state.network.send_message(FiberActorMessage::new_command(
                FiberActorCommand::PaymentTlcUpdated(session_key),
            ));
        }
    }

    fn settle_onchain_fulfilled_invoice(&self, payment_hash: Hash256) {
        SettleOnChainFulfilledInvoiceCommand::new(payment_hash, &self.store).run();
    }

    fn retry_hold_tlc_sets(&self, myself: &FiberActorRef, rearm_timeouts: bool) {
        let current_time = now_timestamp_as_millis_u64();
        for (payment_hash, hold_tlcs) in self.store.get_node_hold_tlcs() {
            if self.store.get_preimage(&payment_hash).is_some() {
                myself
                    .send_message(FiberActorMessage::new_command(
                        FiberActorCommand::SettleReceivedHoldTlcSet(payment_hash),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }

            if self.store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received) {
                continue;
            }

            let already_timeout = hold_tlcs
                .iter()
                .any(|hold_tlc| current_time >= hold_tlc.hold_expire_at);
            if already_timeout {
                debug!("Timeout {payment_hash} hold tlcs {}", hold_tlcs.len());
                for hold_tlc in hold_tlcs {
                    myself
                        .send_message(FiberActorMessage::new_command(
                            FiberActorCommand::TimeoutHoldTlc(
                                payment_hash,
                                hold_tlc.channel_id,
                                hold_tlc.tlc_id,
                            ),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
            } else if rearm_timeouts {
                for hold_tlc in hold_tlcs {
                    let delay =
                        Duration::from_millis(hold_tlc.hold_expire_at.saturating_sub(current_time));
                    myself.send_after(delay, move || {
                        FiberActorMessage::new_command(FiberActorCommand::TimeoutHoldTlc(
                            payment_hash,
                            hold_tlc.channel_id,
                            hold_tlc.tlc_id,
                        ))
                    });
                }
            }
        }
    }

    async fn recover_persisted_payments(
        &self,
        myself: &FiberActorRef,
        state: &mut FiberActorState<S, C>,
        payment_hashes: HashSet<PaymentSessionKey>,
    ) {
        // Mark persisted non-closed local channels as offline in NetworkGraph until their
        // peers reestablish and emit OwnedChannelUpdateEvent::Up, so load_from_store()
        // cannot expose offline public local channels to pathfinding during startup.
        {
            let mut graph = self.network_graph.write().await;
            for (_, channel_id, _) in self.store.get_channel_states(None) {
                if state.is_channel_online(&channel_id) {
                    continue;
                }
                if let Some(outpoint) = self
                    .store
                    .get_channel_actor_state(&channel_id)
                    .filter(|channel| !channel.is_closed())
                    .and_then(|channel| channel.get_funding_transaction_outpoint())
                {
                    graph.mark_owned_channel_offline(outpoint);
                }
            }
        }
        // Trigger hold tlc fulfill retry and timeout checks at startup.
        self.retry_hold_tlc_sets(myself, true);
        // Recover only channel-owned work and indexed attempts. Scanning payment
        // history here makes every restart grow with the node's lifetime traffic.
        for payment_hash in payment_hashes {
            let Some(session) = self.store.get_payment_session(payment_hash) else {
                continue;
            };
            if can_recover_failed_mpp_part(&session, &self.store) {
                state.pending_mpp_recoveries.insert(session.session_key());
            }
            if !session.status.is_final() || session.has_pending_payment_work(&self.store) {
                myself
                    .send_message(FiberActorMessage::new_command(
                        FiberActorCommand::PaymentTlcUpdated(session.session_key()),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
            } else {
                // A crash may leave only the index after all work and the final
                // result were committed. Retire that stale recovery entry.
                if session.status == PaymentStatus::Failed {
                    self.store.publish_payment_result(payment_hash);
                }
                self.store.clear_attempts_channel_index(payment_hash);
            }
            let Some(context) = session.request.trampoline_context.as_ref() else {
                continue;
            };
            let upstream_pending = context.previous_tlcs.iter().any(|prev_tlc| {
                self.store
                    .get_channel_actor_state(&prev_tlc.prev_channel_id)
                    .and_then(|channel| {
                        channel
                            .tlc_state
                            .get(&TLCId::Received(prev_tlc.prev_tlc_id))
                            .map(|tlc| tlc.removed_reason.is_none())
                    })
                    .unwrap_or(false)
            });
            if upstream_pending
                && (session.status.is_final() || session.payment_preimage().is_some())
            {
                state
                    .resolve_trampoline_upstream(myself.clone(), session.session_key(), None)
                    .await;
            }
        }
    }

    fn timeout_hold_tlc(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        payment_hash: Hash256,
        channel_id: Hash256,
        tlc_id: u64,
    ) {
        let hold_still_owned = self
            .store
            .get_payment_hold_tlcs(payment_hash)
            .iter()
            .any(|hold| hold.channel_id == channel_id && hold.tlc_id == tlc_id);
        if !hold_still_owned {
            trace!(
                "Ignoring stale hold timeout after ownership handoff: payment_hash={:?} channel_id={:?} tlc_id={:?}",
                payment_hash,
                channel_id,
                tlc_id,
            );
            return;
        }

        if self.store.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Received) {
            // When invoice is marked as received, we ignore the hold TLC timeout and only
            // remove the TLC when it actually expires. Once it is close enough to expiry,
            // the live ChannelActor removes it during periodic TLC maintenance.
            return;
        }

        let channel_actor_state = self.store.get_channel_actor_state(&channel_id);
        let tlc = channel_actor_state
            .as_ref()
            .and_then(|state| state.tlc_state.get(&TLCId::Received(tlc_id)));
        let Some(tlc) = tlc else {
            trace!(
                "Timeout tlc {:?} (payment hash {:?}) for channel {:?}: tlc is settled or not found, just unhold it",
                tlc_id, payment_hash, channel_id
            );
            // remove hold tlc from store
            self.store
                .remove_payment_hold_tlc(&payment_hash, &channel_id, tlc_id);
            return;
        };
        // Never time out an upstream TLC that belongs to an active or queued downstream forward (#1).
        if tlc.forwarding_tlc.is_some()
            || channel_actor_state
                .as_ref()
                .is_some_and(|st| st.is_waiting_forward_result_for_received_tlc(tlc.tlc_id))
        {
            self.store
                .remove_payment_hold_tlc(&payment_hash, &channel_id, tlc_id);
            return;
        }

        debug!(
            "Removing timeout hold tlc: payment_hash={:?} channel_id={:?} tlc_id={:?}",
            payment_hash, channel_id, tlc_id
        );

        self.forward_remove_tlc_to_channel(
            myself,
            state,
            channel_id,
            RemoveTlcCommand {
                id: tlc.id(),
                reason: RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                    TlcErr::new(TlcErrorCode::HoldTlcTimeout),
                    &tlc.shared_secret,
                )),
            },
            move |result| FiberActorCommand::RemoveTlcResult {
                channel_id,
                tlc_id,
                hold_payment_hash: Some(payment_hash),
                result,
            },
        );
    }

    fn cleanup_resolved_hold_tlcs(&self, payment_hash: Hash256, include_fulfilled: bool) {
        let should_clean = |reason: &RemoveTlcReason| {
            include_fulfilled || matches!(reason, RemoveTlcReason::RemoveTlcFail(_))
        };
        for hold in self.store.get_payment_hold_tlcs(payment_hash) {
            let Some(channel) = self.store.get_channel_actor_state(&hold.channel_id) else {
                continue;
            };
            let id = TLCId::Received(hold.tlc_id);
            if channel.tlc_state.get(&id).is_some_and(|tlc| {
                tlc.payment_hash == payment_hash
                    && (tlc.removed_reason.as_ref().is_some_and(should_clean)
                        || channel.retryable_tlc_operations.iter().any(|op| {
                            matches!(
                                op,
                                fiber_types::RetryableTlcOperation::RemoveTlc(queued, reason)
                                    if *queued == id && should_clean(reason)
                            )
                        }))
            }) {
                self.store
                    .remove_payment_hold_tlc(&payment_hash, &hold.channel_id, hold.tlc_id);
            }
        }
    }

    fn settle_hold_tlc_set(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        payment_hash: Hash256,
    ) {
        self.cleanup_resolved_hold_tlcs(payment_hash, false);
        let in_flight_fails: HashSet<(Hash256, u64)> = state
            .pending_remove_tlcs
            .iter()
            .filter(|(_, kind)| matches!(kind, PendingRemoveTlcKind::Fail))
            .map(|(key, _)| *key)
            .collect();
        let settlements = SettleTlcSetCommand::new_hold_tlc_set_excluding(
            payment_hash,
            &self.store,
            false,
            &in_flight_fails,
        )
        .run();
        self.apply_tlc_settlements(myself, state, settlements, Some(payment_hash));
    }

    fn settle_received_hold_tlc_set(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        payment_hash: Hash256,
    ) {
        // Recover the overlap after a channel's durable queue write but before
        // RemoveTlcResult removed the hold. These TLCs are intentionally excluded
        // by can_auto_fulfill_received_tlc: recomputing a settlement would replace
        // the already selected outcome. Complete only the ownership handoff.
        self.cleanup_resolved_hold_tlcs(payment_hash, true);
        let in_flight_fails: HashSet<(Hash256, u64)> = state
            .pending_remove_tlcs
            .iter()
            .filter(|(_, kind)| matches!(kind, PendingRemoveTlcKind::Fail))
            .map(|(key, _)| *key)
            .collect();
        let settlements = SettleTlcSetCommand::new_hold_tlc_set_excluding(
            payment_hash,
            &self.store,
            true,
            &in_flight_fails,
        )
        .run();
        self.apply_tlc_settlements(myself, state, settlements, Some(payment_hash));
    }

    fn settle_tlc_set(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        payment_hash: Hash256,
        channel_tlc_ids: Vec<(Hash256, u64)>,
    ) {
        let settle_command = if channel_tlc_ids.is_empty() {
            SettleTlcSetCommand::new_hold_tlc_set(payment_hash, &self.store)
        } else {
            let channel_tlc_ids: Vec<_> = channel_tlc_ids
                .into_iter()
                .filter(|key| !state.pending_remove_tlcs.contains_key(key))
                .collect();
            if channel_tlc_ids.is_empty() {
                return;
            }
            SettleTlcSetCommand::new_immediate_tlc_set(payment_hash, channel_tlc_ids, &self.store)
        };

        self.apply_tlc_settlements(myself, state, settle_command.run(), Some(payment_hash));
    }

    fn apply_tlc_settlements(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        settlements: Vec<TlcSettlement>,
        hold_payment_hash: Option<Hash256>,
    ) {
        for tlc_settlement in settlements {
            let channel_id = tlc_settlement.channel_id();
            let tlc_id = tlc_settlement.tlc_id();
            self.forward_remove_tlc_to_channel(
                myself.clone(),
                state,
                channel_id,
                tlc_settlement.remove_tlc_command().clone(),
                move |result| FiberActorCommand::RemoveTlcResult {
                    channel_id,
                    tlc_id,
                    hold_payment_hash,
                    result,
                },
            );
        }
    }

    /// Async version of check_channel_shutdown that runs in spawned task.
    /// Checks if the channel funding cell has been spent (indicating remote force close).
    async fn check_channel_shutdown(
        chain_client: C,
        myself: FiberActorRef,
        channel_id: Hash256,
        funding_lock_script: Script,
    ) {
        match chain_client.get_shutdown_tx(funding_lock_script).await {
            Ok(shutdown_tx) => {
                let _ = myself.send_message(FiberActorMessage::Command(
                    FiberActorCommand::RemoteForceShutdownChannel(channel_id, shutdown_tx),
                ));
            }
            Err(err) => {
                tracing::error!("Failed to check shutdown tx for channel {channel_id:?}: {err:?}");
            }
        }
    }
}

impl<S, C> FiberActorCore<S, C>
where
    S: ChannelActorStateStore + Clone + Send + Sync + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    /// Async version of check_channel_shutdown_settlement that runs in spawned task.
    /// Checks if the commitment transaction outputs have been spent (indicating settlement complete).
    pub(crate) async fn check_channel_shutdown_settlement(
        chain_client: C,
        myself: FiberActorRef,
        state: ChannelActorState,
        store: S,
        tracker: ShutdownSettlementCheckTracker,
    ) {
        let channel_id = state.get_id();
        let ChannelState::Closed(flags) = state.state else {
            return;
        };
        if !flags.contains(CloseFlags::WAITING_ONCHAIN_SETTLEMENT) {
            return;
        }

        let has_valid_snapshot = state.load_shutdown_settlement_record(&store).is_some();
        let is_confirmed = flags.contains(CloseFlags::ONCHAIN_SETTLEMENT_CONFIRMED);

        if is_confirmed && has_valid_snapshot {
            return;
        }

        let Some(tx_hash) = state.shutdown_transaction_hash.clone() else {
            debug!(
                "stop check channel settlement, {:?} missing shutdown tx hash",
                channel_id
            );
            return;
        };

        let tx_response = match chain_client.get_transaction(tx_hash.clone()).await {
            Ok(response) => response,
            Err(err) => {
                error!(
                    "Failed to load commitment tx {:?} during settlement check: {:?}",
                    tx_hash, err
                );
                return;
            }
        };

        let Some(tx) = tx_response.transaction else {
            debug!(
                "Commitment tx {:?} not available when checking settlement",
                tx_hash
            );
            return;
        };

        if let Some(funding_outpoint) = state.get_funding_transaction_outpoint() {
            let spends_funding = tx
                .inputs()
                .into_iter()
                .any(|input| input.previous_output() == funding_outpoint);
            if !spends_funding {
                warn!(
                    "Commitment tx {:?} does not spend channel {:?} funding outpoint {:?}",
                    tx_hash, channel_id, funding_outpoint
                );
                return;
            }
        }

        let Some(output) = tx.outputs().get(0) else {
            warn!(
                "Commitment tx {:?} has no outputs when checking settlement",
                tx_hash
            );
            return;
        };

        let lock = output.lock();
        if !has_valid_snapshot {
            if let Some(channel_data) = store.get_local_watch_channel(&channel_id) {
                let superseded = store.get_local_superseded_remote_settlements(&channel_id);
                if let Some((for_remote, commitment_number, settlement_data)) =
                    recover_shutdown_settlement_data_with_superseded(
                        &channel_data,
                        &superseded,
                        &lock,
                    )
                {
                    let record = ShutdownSettlementRecord {
                        shutdown_tx_hash: tx_hash.clone(),
                        for_remote,
                        commitment_number,
                        settlement_data,
                    };
                    if !state.matches_shutdown_settlement_record(&record) {
                        warn!(
                            "Commitment direction does not match channel {:?} close flags",
                            channel_id
                        );
                        return;
                    }
                    store.store_shutdown_settlement_record(&channel_id, &record);
                    let _ = myself.send_message(FiberActorMessage::new_event(
                        FiberActorEvent::ChannelSettlementRecovered(channel_id, record),
                    ));
                }
            }
        }

        if is_confirmed {
            return;
        }

        let first_created_block = match tx_response.tx_status {
            ckb_types::core::tx_pool::TxStatus::Committed(block_number, _, _) => Some(block_number),
            _ => None,
        };
        let first_outpoint = OutPoint::new(tx_hash.pack(), 0);
        let first_output_data = tx.outputs_data().get(0).unwrap_or_default();
        let mut cursor = tracker.get_cursor(&channel_id);
        let outcome = crate::ckb::settlement::check_settlement_liveness(
            &chain_client,
            &first_outpoint,
            &output,
            first_output_data.raw_data(),
            first_created_block,
            &mut cursor,
        )
        .await;
        tracker.set_cursor(channel_id, cursor);
        match outcome {
            Ok(
                crate::ckb::settlement::SettlementCheckOutcome::Live(_)
                | crate::ckb::settlement::SettlementCheckOutcome::InProgress(_),
            ) => return,
            Ok(crate::ckb::settlement::SettlementCheckOutcome::Completed) => {}
            Err(err) => {
                error!(
                    "Failed to check commitment settlement status for {:?}: {:?}",
                    channel_id, err
                );
                return;
            }
        }

        // Notify actor that settlement is complete
        let _ = myself.send_message(FiberActorMessage::new_event(
            FiberActorEvent::ChannelSettlementCompleted(channel_id),
        ));
    }
}

#[allow(dead_code)]
pub(crate) async fn check_channel_shutdown_settlement<S, C>(
    chain_client: C,
    myself: ActorRef<NetworkActorMessage>,
    state: ChannelActorState,
    store: S,
) where
    S: ChannelActorStateStore + Clone + Send + Sync + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    FiberActorCore::<S, C>::check_channel_shutdown_settlement(
        chain_client,
        FiberActorRef::from_network(&myself),
        state,
        store,
        ShutdownSettlementCheckTracker::default(),
    )
    .await
}

impl<S, C> FiberActorCore<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    // Check shutdown tx of a channel, shutdown channel if channel is force closed by remote
    async fn handle_remote_channel_shutdown(
        &self,
        myself: FiberActorRef,
        channel_id: Hash256,
        response: GetShutdownTxResponse,
    ) {
        let Some(state) = self.store.get_channel_actor_state(&channel_id) else {
            tracing::debug!("skip check channel shutdown, can't find {channel_id:?} actor state");
            return;
        };

        if !matches!(
            state.state,
            ChannelState::ChannelReady
                | ChannelState::ShuttingDown(..)
                | ChannelState::AwaitingChannelReady(_)
        ) {
            return;
        }

        if let GetShutdownTxResponse {
            transaction: Some(tx),
            tx_status: TxStatus::Committed(..),
        } = response
        {
            if matches_cooperative_close_tx(&state, &tx.hash()) {
                let channel_id = state.get_id();
                let pubkey = state.get_remote_pubkey();
                let tx_hash = tx.hash();
                tracing::debug!(
                    "channel {channel_id:?} cooperative close tx {tx_hash:?} observed committed on chain; routing through confirmation tracer"
                );
                myself
                    .send_message(FiberActorMessage::Event(
                        FiberActorEvent::ClosingTransactionPending(channel_id, pubkey, tx, false),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                return;
            }
            if tx.outputs().len() == 1 {
                if let Some(output) = tx.outputs().get(0) {
                    let expected_commitment_lock = crate::ckb::contracts::get_script_by_contract(
                        crate::ckb::contracts::Contract::CommitmentLock,
                        &[],
                    );
                    let output_lock = output.lock();
                    if output_lock.code_hash() == expected_commitment_lock.code_hash()
                        && output_lock.hash_type() == expected_commitment_lock.hash_type()
                    {
                        let output_lock_args = output_lock.args().raw_data();
                        let remote_lock_args =
                            &blake2b_256(state.get_commitment_lock_script_xonly(true))[0..20];
                        let local_lock_args =
                            &blake2b_256(state.get_commitment_lock_script_xonly(false))[0..20];
                        if output_lock_args.get(0..20) == Some(remote_lock_args) {
                            let channel_id = state.get_id();
                            let pubkey = state.get_remote_pubkey();
                            let tx_hash = tx.hash();
                            if let Some(channel_data) =
                                self.store.get_local_watch_channel(&channel_id)
                            {
                                if let Some((for_remote, commitment_number, settlement_data)) =
                                    verify_and_select_settlement_data(&channel_data, &output.lock())
                                {
                                    let record = ShutdownSettlementRecord {
                                        shutdown_tx_hash: tx_hash.unpack(),
                                        for_remote,
                                        commitment_number,
                                        settlement_data: settlement_data.clone(),
                                    };
                                    self.store
                                        .store_shutdown_settlement_record(&channel_id, &record);
                                }
                            }
                            tracing::debug!("channel {channel_id:?} is shutdown by remote");
                            myself
                                .send_message(FiberActorMessage::Event(
                                    FiberActorEvent::ClosingTransactionConfirmed(
                                        pubkey, channel_id, tx_hash, true, false,
                                    ),
                                ))
                                .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                        } else if output_lock_args.get(0..20) == Some(local_lock_args) {
                            let channel_id = state.get_id();
                            let pubkey = state.get_remote_pubkey();
                            let tx_hash = tx.hash();
                            tracing::debug!(
                                "channel {channel_id:?} local force close tx {tx_hash:?} observed committed on chain; routing through confirmation tracer"
                            );
                            myself
                                .send_message(FiberActorMessage::Event(
                                    FiberActorEvent::ClosingTransactionPending(
                                        channel_id, pubkey, tx, true,
                                    ),
                                ))
                                .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                        }
                    }
                }
            }
        }
    }

    pub fn add_invoice(
        &self,
        invoice: CkbInvoice,
        preimage: Option<Hash256>,
    ) -> Result<(), InvoiceError> {
        let payment_hash = invoice.payment_hash();
        if self.store.get_invoice(payment_hash).is_some() {
            return Err(InvoiceError::InvoiceAlreadyExists);
        }
        self.store.insert_invoice(invoice, preimage)
    }

    pub fn settle_invoice(
        &self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
        payment_preimage: Hash256,
    ) -> Result<(), SettleInvoiceError> {
        let invoice = self
            .store
            .get_invoice(&payment_hash)
            .ok_or(SettleInvoiceError::InvoiceNotFound)?;

        let hash_algorithm = invoice.hash_algorithm().copied().unwrap_or_default();
        let hash = hash_algorithm.hash(payment_preimage);
        if hash.as_slice() != payment_hash.as_ref() {
            return Err(SettleInvoiceError::HashMismatch);
        }

        // Allow only settling Received invoice. When the invoice is Received, it's safe to notify
        // that the preimage can be revealed.
        match self.store.get_invoice_status(&payment_hash) {
            Some(CkbInvoiceStatus::Received) => {}
            Some(CkbInvoiceStatus::Open) => {
                if invoice.is_expired() {
                    return Err(SettleInvoiceError::InvoiceAlreadyExpired);
                }
                return Err(SettleInvoiceError::InvoiceStillOpen);
            }
            Some(CkbInvoiceStatus::Cancelled) => {
                return Err(SettleInvoiceError::InvoiceAlreadyCancelled);
            }
            Some(CkbInvoiceStatus::Expired) => {
                return Err(SettleInvoiceError::InvoiceAlreadyExpired);
            }
            Some(CkbInvoiceStatus::Paid) => return Err(SettleInvoiceError::InvoiceAlreadyPaid),
            None => return Err(SettleInvoiceError::InvoiceNotFound),
        }

        self.store.insert_preimage(payment_hash, payment_preimage);
        // Notify watchtower about the preimage so it can settle TLCs on-chain if needed
        // (e.g., after force close).
        myself
            .send_message(FiberActorMessage::new_notification(
                NetworkServiceEvent::PreimageCreated(payment_hash, payment_preimage),
            ))
            .expect(ASSUME_NETWORK_MYSELF_ALIVE);
        // We will send network actor a message to settle the invoice immediately if possible.
        let _ = myself.send_message(FiberActorMessage::new_command(
            FiberActorCommand::SettleReceivedHoldTlcSet(payment_hash),
        ));

        Ok(())
    }

    pub fn cancel_invoice(
        &self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
    ) -> Result<(), CancelInvoiceError> {
        let invoice = self
            .store
            .get_invoice(&payment_hash)
            .ok_or(CancelInvoiceError::InvoiceNotFound)?;
        let status = match self
            .store
            .get_invoice_status(&payment_hash)
            .ok_or(CancelInvoiceError::InvoiceNotFound)?
        {
            CkbInvoiceStatus::Open if invoice.is_expired() => CkbInvoiceStatus::Expired,
            status => status,
        };

        match status {
            CkbInvoiceStatus::Paid => return Err(CancelInvoiceError::InvoiceAlreadyPaid),
            CkbInvoiceStatus::Cancelled => return Err(CancelInvoiceError::InvoiceAlreadyCancelled),
            CkbInvoiceStatus::Received if self.store.get_preimage(&payment_hash).is_some() => {
                return Err(CancelInvoiceError::PaymentPreimageAlreadyExists);
            }
            _ => {}
        }

        self.store
            .update_invoice_status(&payment_hash, CkbInvoiceStatus::Cancelled)
            .map_err(|err| CancelInvoiceError::InternalError(err.to_string()))?;

        let _ = myself.send_message(FiberActorMessage::new_command(
            FiberActorCommand::SettleHoldTlcSet(payment_hash),
        ));

        Ok(())
    }

    async fn handle_send_onion_packet_command(
        &self,
        state: &mut FiberActorState<S, C>,
        command: SendOnionPacketCommand,
    ) -> Result<Option<oneshot::Receiver<Result<AddTlcResponse, TlcErr>>>, TlcErr> {
        trace!("Entering handle_send_onion_packet_command");
        let SendOnionPacketCommand {
            upstream_tlc_key,
            peeled_onion_packet,
            previous_tlc,
            payment_hash,
            attempt_id,
        } = command;

        // Trampoline forwarding: the onion for this node is the last hop, but contains an
        // encrypted payload telling us the real final recipient and parameters.
        if let Some(trampoline_bytes) = peeled_onion_packet.current.trampoline_onion() {
            return self
                .forward_trampoline_packet(
                    state,
                    &trampoline_bytes,
                    previous_tlc,
                    payment_hash,
                    peeled_onion_packet.current.amount,
                )
                .await
                .map(|()| None);
        }

        let info = peeled_onion_packet.current.clone();
        let shared_secret = peeled_onion_packet.shared_secret;
        let channel_outpoint = OutPoint::new(info.funding_tx_hash.into(), 0);
        let channel_id = match state.outpoint_channel_map.get(&channel_outpoint) {
            Some(channel_id) if state.is_channel_online(channel_id) => *channel_id,
            _ => {
                error!(
                    "Channel id not found in outpoint_channel_map with {:?}, are we connected to the peer?",
                    channel_outpoint
                );
                let tlc_err = TlcErr::new_channel_fail(
                    TlcErrorCode::UnknownNextPeer,
                    state.get_public_key(),
                    channel_outpoint.clone(),
                    None,
                );
                return Err(tlc_err);
            }
        };
        let channel_allowed = if upstream_tlc_key.is_some() {
            !state.jit.is_channel_reserved_or_opening(channel_id)
        } else {
            state
                .jit
                .allows_channel_for_payment(channel_id, payment_hash)
        };
        if !channel_allowed {
            error!(
                "Channel {:?} is reserved for a different JIT payment than {:?}",
                channel_id, payment_hash
            );
            return Err(TlcErr::new_channel_fail(
                TlcErrorCode::TemporaryChannelFailure,
                state.get_public_key(),
                channel_outpoint,
                None,
            ));
        }
        // Refuse to forward a single-part payment whose persisted session has already been
        // finalized (e.g. failed by JitOfflineHoldTimeout while PaymentActor was still building
        // its route).
        let session_key = PaymentSessionKey {
            payment_hash,
            upstream_tlc_key,
        };
        if let Some(session) = state.store.get_payment_session(session_key) {
            if !session.request.allow_mpp && session.status.is_final() {
                error!(
                    "Refusing to forward payment {:?} because its session is already {:?}",
                    session_key, session.status
                );
                return Err(TlcErr::new_node_fail(
                    TlcErrorCode::TemporaryNodeFailure,
                    state.get_public_key(),
                ));
            }
        }
        // Only a payment JIT is tracking is tied to its incoming TLC. An ordinary
        // trampoline forward, including one that already succeeded one MPP part,
        // must still be able to send.
        if upstream_tlc_key.is_none()
            && state.jit_payment_depends_on_upstream(payment_hash)
            && !state.jit_upstream_still_held(payment_hash)
        {
            error!(
                "Refusing to forward payment {:?} because its upstream TLC is gone",
                payment_hash
            );
            return Err(TlcErr::new_node_fail(
                TlcErrorCode::TemporaryNodeFailure,
                state.get_public_key(),
            ));
        }

        let (send, recv) = oneshot::channel();
        let rpc_reply = RpcReplyPort::from(send);
        let command = ChannelCommand::AddTlc(
            AddTlcCommand {
                upstream_tlc_key,
                amount: info.amount,
                payment_hash,
                attempt_id,
                expiry: info.expiry,
                hash_algorithm: info.hash_algorithm,
                onion_packet: peeled_onion_packet.next.clone(),
                shared_secret,
                is_trampoline_hop: false,
                previous_tlc,
            },
            rpc_reply,
        );
        trace!(
            "Sending AddTlcCommand to {}, command {:?}",
            channel_id,
            command
        );
        // we have already checked the channel_id is valid,
        match state.send_command_to_channel(channel_id, command).await {
            Ok(_) => {
                return Ok(Some(recv));
            }
            Err(err) => {
                error!(
                    "Failed to send onion packet to channel: {:?} with err: {:?}",
                    channel_id, err
                );
                let tlc_error = self.get_tlc_error(state, &err, &channel_outpoint);
                return Err(tlc_error);
            }
        }
    }

    async fn handle_retry_send_payment(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        session_key: PaymentSessionKey,
        attempt_id: Option<u64>,
        from_timer: bool,
    ) {
        let payment_hash = session_key.payment_hash;
        if session_key.upstream_tlc_key.is_none() {
            if from_timer {
                state.jit_retry_armed.remove(&payment_hash);
            }
            // A reserved channel can already look routable. That used to skip
            // the upstream check and forward after the incoming TLC was gone.
            if state.jit_payment_depends_on_upstream(payment_hash)
                && !state.jit_upstream_still_held(payment_hash)
            {
                state.jit_retry_delay_ms.remove(&payment_hash);
                state.jit_retry_armed.remove(&payment_hash);
                state
                    .fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                    .await;
                let network_graph = self.network_graph.clone();
                state.drain_jit_pumps(&myself, network_graph).await;
                return;
            }
            if state.jit.is_parked_offline(payment_hash) {
                return;
            }
            if let Some(hold) = state.jit.offline_hold(&payment_hash).cloned() {
                if now_timestamp_as_millis_u64() >= hold.deadline_ms {
                    let _ = myself.send_message(FiberActorMessage::new_command(
                        FiberActorCommand::JitOfflineHoldTimeout(payment_hash),
                    ));
                    return;
                }
                let (can_forward, has_asset_channel) = state
                    .store
                    .get_payment_session(payment_hash)
                    .map(|session| {
                        (
                            state.peer_asset_channel_can_forward(
                                &hold.peer,
                                session.request.amount,
                                payment_hash,
                                &session.request.udt_type_script,
                            ),
                            state.peer_has_asset_channel(
                                &hold.peer,
                                session.request.amount,
                                payment_hash,
                                &session.request.udt_type_script,
                            ),
                        )
                    })
                    .unwrap_or((false, false));
                if !can_forward {
                    if state.is_peer_available(&hold.peer) && !has_asset_channel {
                        state.clear_offline_hold(&payment_hash);
                        let _ = myself.send_message(FiberActorMessage::new_command(
                            FiberActorCommand::MaybeOpenJitChannel(payment_hash, hold.peer),
                        ));
                        return;
                    }
                    state.jit.clear_offline_hold_waking(&payment_hash);
                    return;
                }
            }
            if state.jit_retry_should_wait(payment_hash) {
                if !state.jit_retry_armed.insert(payment_hash) {
                    return;
                }
                // Stretch the wait so a parked payment does not wake the actor
                // every 50 ms for the whole TLC lifetime. ChannelReady resets it.
                let (delay_ms, next_delay_ms) =
                    jit_retry_backoff(state.jit_retry_delay_ms.get(&payment_hash).copied());
                state.jit_retry_delay_ms.insert(payment_hash, next_delay_ms);
                myself.send_after(Duration::from_millis(delay_ms), move || {
                    FiberActorMessage::new_event(FiberActorEvent::RetrySendPaymentTimer(
                        session_key,
                        attempt_id,
                    ))
                });
                return;
            }
            state.jit_retry_delay_ms.remove(&payment_hash);
            state.jit_retry_armed.remove(&payment_hash);
        }
        let message = if state.pending_mpp_recoveries.contains(&session_key) {
            PaymentActorMessage::RecoverFailedMpp(attempt_id)
        } else {
            PaymentActorMessage::RetrySendPayment(attempt_id)
        };
        Box::pin(self.resume_payment_actor_and_send_command(myself, state, session_key, message))
            .await;
    }

    async fn forward_trampoline_packet(
        &self,
        state: &mut FiberActorState<S, C>,
        trampoline_bytes: &[u8],
        previous_tlc: Option<PrevTlcInfo>,
        payment_hash: Hash256,
        incoming_amount: u128,
    ) -> Result<(), TlcErr> {
        if !state.features.supports_trampoline_routing() {
            error!(
                "Trampoline forwarding rejected: local node does not support trampoline routing"
            );
            return Err(TlcErr::new_node_fail(
                TlcErrorCode::RequiredNodeFeatureMissing,
                state.get_public_key(),
            ));
        }
        let Some(prev_tlc) = previous_tlc else {
            error!("Trampoline forwarding rejected: missing previous TLC");
            return Err(TlcErr::new_node_fail(
                TlcErrorCode::InvalidOnionPayload,
                state.get_public_key(),
            ));
        };
        let trampoline_packet = TrampolineOnionPacket::new(trampoline_bytes.to_vec());
        let prev_channel_state = self
            .store
            .get_channel_actor_state(&prev_tlc.prev_channel_id)
            .ok_or_else(|| {
                TlcErr::new_node_fail(TlcErrorCode::TemporaryNodeFailure, state.get_public_key())
            })?;
        let udt_type_script = prev_channel_state.funding_udt_type_script.clone();
        let peeled_trampoline = trampoline_packet
            .peel(&state.private_key, Some(payment_hash.as_ref()), SECP256K1)
            .map_err(|_| {
                TlcErr::new_node_fail(TlcErrorCode::TemporaryNodeFailure, state.get_public_key())
            })?;
        match peeled_trampoline.current {
            TrampolineHopPayload::Forward {
                next_node_id,
                amount_to_forward,
                hash_algorithm,
                build_max_fee_amount,
                tlc_expiry_delta,
                tlc_expiry_limit,
                max_parts,
            } => {
                let upstream_peer = prev_channel_state.get_remote_pubkey();
                let now_ms = now_timestamp_as_millis_u64();
                if state.trampoline_probe_rate_limited(&upstream_peer, now_ms) {
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::TemporaryNodeFailure,
                        state.get_public_key(),
                    ));
                }
                // Check existing channel state and JIT open eligibility before
                // deciding `allow_equal_fee` so private JIT registration existence
                // is not leaked when no JIT open would actually occur.
                let has_asset_channel = state.peer_has_asset_channel(
                    &next_node_id,
                    amount_to_forward,
                    payment_hash,
                    &udt_type_script,
                );
                let peer_online = state.is_peer_available(&next_node_id);
                let peer_has_live_reg =
                    peer_online && state.jit.serves_asset(&next_node_id, &udt_type_script);
                let peer_rejected_jit_feature = state
                    .p2p_peer_features
                    .get(&next_node_id)
                    .is_some_and(|features| !features.supports_jit_channel());
                let offline_jit_holdable = !peer_online
                    && !peer_has_live_reg
                    && !peer_rejected_jit_feature
                    && state.jit.config().offline_hold_enabled()
                    && state
                        .jit
                        .serves_persisted_asset(&next_node_id, &udt_type_script, now_ms);
                let registered_for_asset = peer_has_live_reg || offline_jit_holdable;
                let receiver_pays_open_fee = udt_type_script.is_none()
                    && registered_for_asset
                    && state
                        .jit
                        .effective_peer_receiver_pays_open_fee(&next_node_id, now_ms);
                let meets_min_amount = match udt_type_script.as_ref() {
                    None => {
                        state.jit.config().serves_ckb()
                            && amount_to_forward
                                >= state.jit.config().min_amount.max(state.tlc_min_value)
                    }
                    Some(script) => state
                        .jit
                        .config()
                        .udt_policy(script)
                        .is_some_and(|policy| amount_to_forward >= policy.min_amount),
                };
                let min_expiry_limit = tlc_expiry_delta.saturating_add(DEFAULT_TLC_EXPIRY_DELTA);
                let jit_open_eligible = !has_asset_channel
                    && max_parts.is_none_or(|parts| parts <= 1)
                    && state.jit.service_enabled()
                    && registered_for_asset
                    && (peer_online || offline_jit_holdable)
                    && meets_min_amount
                    && tlc_expiry_limit >= min_expiry_limit
                    && !state.jit.effective_amount_exceeds_registration(
                        &next_node_id,
                        &udt_type_script,
                        amount_to_forward,
                        now_ms,
                    );
                let allow_equal_fee = if !jit_open_eligible {
                    false
                } else if udt_type_script.is_some() {
                    true
                } else {
                    state
                        .jit
                        .effective_allows_zero_open_fee(&next_node_id, now_ms)
                        || receiver_pays_open_fee
                };
                if incoming_amount < amount_to_forward
                    || (incoming_amount == amount_to_forward && !allow_equal_fee)
                {
                    state.record_trampoline_probe_failure(upstream_peer, now_ms);
                    error!(
                        "Trampoline forwarding fee insufficient: incoming {}, forward {}",
                        incoming_amount, amount_to_forward
                    );
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::FeeInsufficient,
                        state.get_public_key(),
                    ));
                }
                let available_fee_amount = incoming_amount.saturating_sub(amount_to_forward);
                if available_fee_amount != build_max_fee_amount {
                    state.record_trampoline_probe_failure(upstream_peer, now_ms);
                    error!(
                        "Trampoline forwarding fee mismatch: available {}, build max {}",
                        available_fee_amount, build_max_fee_amount
                    );
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::InvalidOnionPayload,
                        state.get_public_key(),
                    ));
                }
                // An existing channel of this asset pays a routing fee only, even
                // when that channel is not reestablished yet. A missing CKB channel
                // must cover the CKB open fee unless the receiver agreed to pay it
                // via carve-out. A missing UDT channel charges 0.
                if udt_type_script.is_none() && jit_open_eligible {
                    if state.jit_rejection_probe_rate_limited(&upstream_peer, now_ms) {
                        return Err(TlcErr::new_node_fail(
                            TlcErrorCode::TemporaryNodeFailure,
                            state.get_public_key(),
                        ));
                    }
                    if state.jit.config().open_fee_required()
                        || (!receiver_pays_open_fee
                            && available_fee_amount < state.jit.config().open_fee_amount())
                    {
                        state.record_jit_rejection_probe_failure_for_peer(upstream_peer, now_ms);
                        error!(
                            "Trampoline forwarding fee {} does not cover JIT open fee {}",
                            available_fee_amount,
                            state.jit.config().open_fee_amount()
                        );
                        return Err(TlcErr::new_node_fail(
                            TlcErrorCode::FeeInsufficient,
                            state.get_public_key(),
                        ));
                    }
                }

                let Some(remaining_trampoline_onion) =
                    peeled_trampoline.next.map(|p| p.into_bytes())
                else {
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::InvalidOnionPayload,
                        state.get_public_key(),
                    ));
                };

                let Some(prev_tlc_info) = prev_channel_state
                    .tlc_state
                    .get(&TLCId::Received(prev_tlc.prev_tlc_id))
                else {
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::TemporaryNodeFailure,
                        state.get_public_key(),
                    ));
                };
                if prev_tlc_info.payment_hash != payment_hash {
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::TemporaryNodeFailure,
                        state.get_public_key(),
                    ));
                }
                // Enforce the same hash-algorithm invariant that the outer onion
                // path enforces at the channel boundary.
                if prev_tlc_info.hash_algorithm != hash_algorithm {
                    error!(
                        "Trampoline forwarding rejected: inner hash_algorithm {:?} does not match upstream TLC hash_algorithm {:?}",
                        hash_algorithm, prev_tlc_info.hash_algorithm
                    );
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::InvalidOnionPayload,
                        state.get_public_key(),
                    ));
                }

                let max_outgoing_tlc_expiry = prev_tlc_info
                    .expiry
                    .checked_sub(prev_channel_state.local_tlc_info.tlc_expiry_delta)
                    .ok_or_else(|| TlcErr::new(TlcErrorCode::IncorrectTlcExpiry))?;
                let min_outgoing_tlc_expiry = now_timestamp_as_millis_u64()
                    .checked_add(tlc_expiry_delta)
                    .ok_or_else(|| TlcErr::new(TlcErrorCode::IncorrectTlcExpiry))?;
                if min_outgoing_tlc_expiry > max_outgoing_tlc_expiry {
                    return Err(TlcErr::new(TlcErrorCode::IncorrectTlcExpiry));
                }

                // Keep the existing payload error precedence, then refuse to start
                // a payment against an upstream TLC that can no longer be settled.
                if buffered_trampoline_upstream_status(
                    &prev_channel_state,
                    payment_hash,
                    prev_tlc.prev_tlc_id,
                ) != BufferedTrampolineUpstreamStatus::Pending
                {
                    return Err(TlcErr::new_node_fail(
                        TlcErrorCode::TemporaryNodeFailure,
                        state.get_public_key(),
                    ));
                }

                let request = TrampolineForwardingRequest {
                    payment_hash,
                    next_node_id,
                    amount_to_forward,
                    hash_algorithm,
                    build_max_fee_amount,
                    tlc_expiry_delta,
                    tlc_expiry_limit,
                    max_parts,
                    udt_type_script,
                    remaining_trampoline_onion,
                    previous_tlc: prev_tlc,
                    max_outgoing_tlc_expiry,
                };

                self.dispatch_trampoline_forwarding(state, request).await
            }
            TrampolineHopPayload::Final { .. } => {
                // The channel actor should directly settle when this node is the final recipient.
                // This case should not happen.
                Err(TlcErr::new_node_fail(
                    TlcErrorCode::TemporaryNodeFailure,
                    state.get_public_key(),
                ))
            }
        }
    }

    async fn dispatch_trampoline_forwarding(
        &self,
        state: &mut FiberActorState<S, C>,
        request: TrampolineForwardingRequest,
    ) -> Result<(), TlcErr> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(port) = state.delivery_port.clone() {
            let network = state.network.clone();
            // The LSP may be activating a tenant and calling back into this actor.
            // Never wait for its answer while holding the public actor's mailbox.
            crate::tasks::spawn(async move {
                let decision = port.accept_trampoline_delivery(request.clone()).await;
                if let Err(error) = network.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::CompleteTrampolineAdmission { request, decision },
                )) {
                    warn!("Failed to deliver hosted trampoline decision: {error}");
                }
            });
            return Ok(());
        }

        self.dispatch_trampoline_payment(state, request).await
    }

    async fn dispatch_trampoline_payment(
        &self,
        state: &mut FiberActorState<S, C>,
        request: TrampolineForwardingRequest,
    ) -> Result<(), TlcErr> {
        let payment_hash = request.payment_hash;
        let receiver = self
            .try_dispatch_trampoline_payment(state, request, None)
            .await
            .map_err(|error| {
                error!("Failed to start trampoline payment: {error}");
                TlcErr::new_node_fail(TlcErrorCode::TemporaryNodeFailure, state.get_public_key())
            })?;
        let network = state.network.clone();
        let source = state.get_public_key();
        // The payment actor calls back into NetworkActor while starting its first send.
        crate::tasks::spawn(async move {
            match receiver.await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    for (previous_tlc, error_code) in error.rejected_tlcs {
                        let error = TlcErr::new_node_fail(error_code, source);
                        let _ = network.send_message(FiberActorMessage::Event(
                            FiberActorEvent::AddTlcResult(
                                payment_hash.into(),
                                None,
                                Err((
                                    ProcessingChannelError::TlcForwardingError(error.clone()),
                                    error,
                                )),
                                Some(previous_tlc),
                            ),
                        ));
                    }
                }
                Err(error) => {
                    // A dropped reply does not establish whether downstream TLCs were sent.
                    warn!(%payment_hash, %error, "Payment actor dropped its startup reply");
                }
            }
        });
        Ok(())
    }

    async fn try_dispatch_trampoline_payment(
        &self,
        state: &mut FiberActorState<S, C>,
        request: TrampolineForwardingRequest,
        upstream_tlc_key: Option<UpstreamTlcKey>,
    ) -> Result<oneshot::Receiver<PaymentStartResult>, DeliveryDispatchError> {
        let mut payment_data = request.into_send_payment_data().map_err(|reason| {
            DeliveryDispatchError::Permanent {
                reason: format!("invalid hosted payment request: {reason}"),
                error_code: TlcErrorCode::InvalidOnionPayload,
            }
        })?;
        payment_data.upstream_tlc_key = upstream_tlc_key;
        let session_key = payment_data.session_key();
        let (send, receiver) = oneshot::channel();
        self.start_payment_actor(
            state.network.clone(),
            state,
            session_key,
            PaymentActorMessage::SendPayment(payment_data, RpcReplyPort::from(send)),
        )
        .await
        .map_err(|error| DeliveryDispatchError::Temporary {
            reason: format!("failed to start hosted payment: {error}"),
        })?;
        Ok(receiver)
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn complete_trampoline_admission(
        &self,
        state: &mut FiberActorState<S, C>,
        request: TrampolineForwardingRequest,
        decision: Result<DeliveryDecision, String>,
    ) -> Result<(), TlcErr> {
        match decision {
            Ok(DeliveryDecision::NotHosted) => {
                self.dispatch_trampoline_payment(state, request).await
            }
            Ok(DeliveryDecision::Buffered) => Ok(()),
            Err(error) => {
                // The port reports both "the service rejected this delivery" and
                // "the service is unreachable"; either way the TLC cannot be
                // forwarded now.
                warn!("Hosted trampoline delivery unavailable: {error}");
                Err(TlcErr::new_node_fail(
                    TlcErrorCode::TemporaryNodeFailure,
                    state.get_public_key(),
                ))
            }
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    async fn fail_buffered_trampoline(
        &self,
        state: &mut FiberActorState<S, C>,
        delivery_port: Option<Arc<dyn HostedDeliveryPort>>,
        request: TrampolineForwardingRequest,
        reason: String,
        error_code: TlcErrorCode,
    ) -> Result<bool, String> {
        if request.previous_tlc.shared_secret.is_none() {
            return Err("cannot fail hosted upstream TLC without its shared secret".into());
        }
        let session_key = request.hosted_session_key();
        if let Some(session) = state.store.get_payment_session(session_key) {
            if session.status != PaymentStatus::Failed {
                return Ok(false);
            }
            // A failed downstream session may still have pending upstream TLCs while
            // hosted delivery waits for a retry. Complete the failure handoff first.
            let settled_in_store = state
                .settle_trampoline_payment(&session, None, None)
                .await?;
            if !settled_in_store {
                return Err(format!(
                    "upstream trampoline settlement dispatched for {session_key:?}; awaiting channel persistence"
                ));
            }
            return Ok(true);
        }

        let mut payment_data = request.into_send_payment_data()?;
        payment_data.upstream_tlc_key = session_key.upstream_tlc_key;
        let now = now_timestamp_as_millis_u64();
        let mut session = PaymentSession::new_session(&state.store, payment_data, 0);
        session.status = PaymentStatus::Failed;
        session.last_error = Some(reason);
        session.last_error_code = Some(error_code);
        session.last_updated_at = now;
        state.store.insert_payment_session(session.clone());
        let settled_in_store = state
            .settle_trampoline_payment(&session, None, None)
            .await?;
        if !settled_in_store {
            return Err(format!(
                "upstream trampoline settlement dispatched for {session_key:?}; awaiting channel persistence"
            ));
        }
        if let Some(port) = delivery_port {
            port.report_settled_payment(SettledPaymentOutcome {
                session_key,
                payment_status: PaymentStatus::Failed,
                failure: session.last_error.clone(),
            });
        }
        Ok(true)
    }

    fn get_tlc_error(
        &self,
        state: &mut FiberActorState<S, C>,
        error: &Error,
        channel_outpoint: &OutPoint,
    ) -> TlcErr {
        let node_id = state.get_public_key();
        match error {
            Error::ChannelNotFound(_) | Error::PeerNotFound(_) | Error::NoSupportedAddress(_) => {
                TlcErr::new_channel_fail(
                    TlcErrorCode::UnknownNextPeer,
                    node_id,
                    channel_outpoint.clone(),
                    None,
                )
            }
            Error::ChannelError(_) => TlcErr::new_channel_fail(
                TlcErrorCode::TemporaryChannelFailure,
                node_id,
                channel_outpoint.clone(),
                None,
            ),
            _ => {
                error!(
                    "Failed to send onion packet to channel: {:?} with err: {:?}",
                    channel_outpoint, error
                );
                TlcErr::new_node_fail(TlcErrorCode::TemporaryNodeFailure, state.get_public_key())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_remove_tlc_event(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        session_key: PaymentSessionKey,
        attempt_id: Option<u64>,
        reason: RemoveTlcReason,
        local_error: Option<TlcErr>,
        completion: Option<PaymentTlcRemoveContext>,
    ) {
        self.resume_payment_actor_and_send_command(
            myself,
            state,
            session_key,
            PaymentActorMessage::OnRemoveTlcEvent {
                attempt_id,
                reason,
                local_error,
                completion,
            },
        )
        .await;
    }

    async fn reconcile_onchain_payer_tlc(
        &self,
        state: &mut FiberActorState<S, C>,
        channel_id: Hash256,
        tlc_id: TLCId,
        payment_hash: Hash256,
        attempt_id: u64,
        payment_preimage: Hash256,
    ) -> Result<(), String> {
        let source_channel = self
            .store
            .get_channel_actor_state(&channel_id)
            .ok_or_else(|| {
                format!("source channel not found for on-chain payer TLC: channel_id={channel_id:?}, tlc_id={tlc_id:?}")
            })?;
        let source_tlc = source_channel.tlc_state.get(&tlc_id).ok_or_else(|| {
            format!("source TLC not found for on-chain payer reconciliation: channel_id={channel_id:?}, tlc_id={tlc_id:?}")
        })?;
        if !source_tlc.is_offered()
            || source_tlc.forwarding_tlc.is_some()
            || source_tlc.payment_hash != payment_hash
            || source_tlc.attempt_id != Some(attempt_id)
        {
            return Err(format!(
                "source TLC metadata does not match on-chain payer reconciliation: channel_id={channel_id:?}, tlc_id={tlc_id:?}, payment_hash={payment_hash:?}, attempt_id={attempt_id}"
            ));
        }
        let source_channel_outpoint = source_channel
            .get_funding_transaction_outpoint()
            .ok_or_else(|| {
                format!("source channel funding outpoint not found for on-chain payer TLC: channel_id={channel_id:?}, tlc_id={tlc_id:?}")
            })?;

        let session_key = source_tlc.session_key();
        if let Some(attempt) = self.store.get_attempt(session_key, attempt_id) {
            // Attempt ids are local to one payment generation and are reused after retry deletes
            // the previous attempts. A proof from the old force-closed channel must therefore be
            // acknowledged as stale instead of being applied to a replacement attempt that only
            // happens to have the same `(session_key, attempt_id)`.
            if !attempt.first_hop_channel_outpoint_eq(&source_channel_outpoint) {
                warn!(
                    "Ignoring stale on-chain payer TLC {:?} in channel {:?}: attempt {:?} now belongs to first-hop channel {:?}",
                    tlc_id,
                    channel_id,
                    attempt_id,
                    attempt.first_hop_channel_outpoint()
                );
                return Ok(());
            }

            if let Some(existing_preimage) = attempt.preimage {
                if existing_preimage != payment_preimage {
                    return Err(format!(
                        "on-chain fulfill preimage conflicts with payment attempt: session_key={session_key:?}, attempt_id={attempt_id}"
                    ));
                }
            }

            if attempt.is_success()
                && attempt.preimage == Some(payment_preimage)
                && self.store.get_persisted_payment_status(session_key)
                    == Some(PaymentStatus::Success)
            {
                state
                    .resolve_trampoline_upstream(state.network.clone(), session_key, None)
                    .await;
                self.store.clear_attempts_channel_index(session_key);
                return Ok(());
            }
        }

        let (send, recv) = oneshot::channel();
        let message = PaymentActorMessage::ReconcileOnChainFulfill {
            attempt_id,
            payment_preimage,
            reply: RpcReplyPort::from(send),
        };

        if let Some(actor) = state.inflight_payments.get(&session_key) {
            actor.send_message(message).map_err(|err| {
                format!(
                    "failed to send on-chain fulfill to payment actor for {session_key:?}: {err}"
                )
            })?;
        } else {
            self.start_payment_actor(state.network.clone(), state, session_key, message)
                .await?;
        }

        tokio::time::timeout(Duration::from_millis(DEFAULT_CHAIN_ACTOR_TIMEOUT), recv)
            .await
            .map_err(|_| {
                format!(
                    "timed out reconciling on-chain fulfill for {session_key:?} attempt {attempt_id}"
                )
            })?
            .map_err(|err| {
                format!(
                    "payment actor stopped while reconciling {session_key:?} attempt {attempt_id}: {err}"
                )
            })??;

        state
            .resolve_trampoline_upstream(state.network.clone(), session_key, None)
            .await;
        Ok(())
    }

    fn on_get_payment(
        &self,
        session_key: &PaymentSessionKey,
    ) -> Result<SendPaymentResponse, Error> {
        match self.store.get_payment_session(*session_key) {
            Some(session_state) => Ok(SendPaymentResponse::from_session(
                session_state,
                &self.store,
            )),
            None => Err(Error::InvalidParameter(format!(
                "Payment session not found: {:?}",
                session_key
            ))),
        }
    }

    async fn on_add_tlc_result_event(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        session_key: PaymentSessionKey,
        attempt_id: Option<u64>,
        add_tlc_result: Result<(Hash256, u64), (ProcessingChannelError, TlcErr)>,
        previous_tlc: Option<PrevTlcInfo>,
    ) {
        if let Some(PrevTlcInfo {
            prev_channel_id: channel_id,
            prev_tlc_id: tlc_id,
            ..
        }) = previous_tlc
        {
            myself
                .send_message(FiberActorMessage::new_command(
                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                        channel_id,
                        command: ChannelCommand::NotifyEvent(ChannelEvent::ForwardTlcResult(
                            ForwardTlcResult {
                                payment_hash: session_key.payment_hash,
                                channel_id,
                                tlc_id,
                                add_tlc_result: add_tlc_result.clone(),
                            },
                        )),
                    }),
                ))
                .expect("network actor alive");
            return;
        }

        self.resume_payment_actor_and_send_command(
            myself,
            state,
            session_key,
            PaymentActorMessage::OnAddTlcResultEvent {
                attempt_id,
                add_tlc_result,
            },
        )
        .await;
    }

    async fn resume_payment_actor_and_send_command(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        session_key: PaymentSessionKey,
        message: PaymentActorMessage,
    ) {
        let message = if let Some(actor) = state.inflight_payments.get(&session_key) {
            match actor.send_message(message) {
                Ok(()) => return,
                Err(ractor::MessagingErr::SendErr(message)) => message,
                Err(err) => {
                    warn!("Failed to send payment message for {session_key:?}: {err}");
                    return;
                }
            }
        } else {
            message
        };
        if matches!(
            message,
            PaymentActorMessage::TlcUpdated
                | PaymentActorMessage::RetrySendPayment(_)
                | PaymentActorMessage::ResumeAfterClosedChannel(_)
                | PaymentActorMessage::RecoverFailedMpp(_)
        ) && self
            .store
            .get_payment_session(session_key)
            .is_none_or(|session| {
                session.status.is_final() && !session.has_pending_payment_work(&self.store)
            })
        {
            // A normal stop may still be queued with the original downstream error.
            // Pure wake-ups must neither replace it nor resurrect a completed payment.
            // Actual outcomes and receipts still need delivery, even after success.
            return;
        }
        if state.inflight_payments.remove(&session_key).is_some() {
            debug!("Retiring dead payment actor for {session_key:?}");
        }
        if let Err(e) = self
            .start_payment_actor(myself, state, session_key, message)
            .await
        {
            warn!("Failed to resume payment actor: {}", e);
        }
    }

    async fn start_payment_with_rpc_reply(
        &self,
        state: &mut FiberActorState<S, C>,
        payment_data: SendPaymentData,
        reply: RpcReplyPort<Result<SendPaymentResponse, String>>,
    ) {
        let session_key = payment_data.session_key();
        let (send, receiver) = oneshot::channel();
        if let Err(error) = self
            .start_payment_actor(
                state.network.clone(),
                state,
                session_key,
                PaymentActorMessage::SendPayment(payment_data, RpcReplyPort::from(send)),
            )
            .await
        {
            let _ = reply.send(Err(error));
            return;
        }
        crate::tasks::spawn(async move {
            let result = match receiver.await {
                Ok(result) => result.map_err(|error| error.message),
                Err(error) => Err(format!("payment actor dropped its startup reply: {error}")),
            };
            let _ = reply.send(result);
        });
    }

    async fn start_payment_actor(
        &self,
        myself: FiberActorRef,
        state: &mut FiberActorState<S, C>,
        session_key: PaymentSessionKey,
        init_command: PaymentActorMessage,
    ) -> Result<(), String> {
        if state.inflight_payments.contains_key(&session_key) {
            error!("Already had a payment actor with the same hash {session_key:?}");

            if let PaymentActorMessage::SendPayment(_, reply) = init_command {
                let _ = reply.send(Err(PaymentStartError {
                    message: format!("Payment session already exists, stop start new payment actor for {session_key:?}"),
                    rejected_tlcs: Vec::new(),
                }));
            }
            return Err(format!(
                "Payment session already exists for {session_key:?}"
            ));
        }

        let args = PaymentActorArguments {
            session_key,
            init_command,
        };
        let initial_jit_fee_probe_state = state
            .jit_fee_probe_states
            .get(&session_key)
            .copied()
            .unwrap_or_default();
        match Actor::spawn_linked(
            Some(format!(
                "Payment-{} Node({:?})",
                session_key,
                myself.get_name(),
            )),
            PaymentActor::new_with_jit_fee_probe_state(
                self.store.clone(),
                self.network_graph.clone(),
                myself.clone(),
                initial_jit_fee_probe_state,
            ),
            args,
            myself.get_cell(),
        )
        .await
        {
            Ok((actor, _handle)) => {
                debug!("Payment actor start {session_key}");
                #[cfg(debug_assertions)]
                debug_event!(
                    state.network,
                    format!("payment actor start: {session_key:?}")
                );
                state.inflight_payments.insert(session_key, actor);
                Ok(())
            }
            Err(err) => {
                error!("Failed to start payment actor: {:?}", err);
                Err(format!("Failed to start payment actor: {:?}", err))
            }
        }
    }

    async fn on_build_payment_router(
        &self,
        command: BuildRouterCommand,
    ) -> Result<PaymentRouter, Error> {
        // Only proceed if we have at least one hop requirement
        let Some(_last_hop) = command.hops_info.last() else {
            return Err(Error::InvalidParameter(
                "No hop requirements provided".to_string(),
            ));
        };

        let source = self.network_graph.read().await.get_source_pubkey();
        let router_hops = self
            .network_graph
            .read()
            .await
            .build_path(source, command)?;

        Ok(PaymentRouter { router_hops })
    }

    /// Core logic for funding a channel transaction and sending the TxUpdate.
    /// Used by both `UpdateChannelFunding` (retry_count=0) and
    /// `RetryUpdateChannelFunding` (retry_count>0).
    async fn do_update_channel_funding(
        &self,
        myself: &FiberActorRef,
        state: &mut FiberActorState<S, C>,
        channel_id: Hash256,
        retry_count: u32,
        transaction: Transaction,
        request: FundingRequest,
    ) -> crate::Result<()> {
        debug!(
            "do_update_channel_funding: channel_id={:?}, attempt={}/{}, local_amount={}, remote_amount={}, fee_rate={}, has_udt={}",
            channel_id,
            retry_count + 1,
            FUNDING_RETRY_MAX_TOTAL_ATTEMPTS,
            request.local_amount,
            request.remote_amount,
            request.funding_fee_rate,
            request.udt_type_script.is_some(),
        );
        let prev_funding_tx_hash = state
            .store
            .get_channel_actor_state(&channel_id)
            .and_then(|s| {
                s.funding_tx.as_ref().map(|tx| {
                    let hash: Hash256 = tx.calc_tx_hash().into();
                    hash
                })
            });
        let tx_for_retry = transaction.clone();
        let request_for_retry = request.clone();
        let old_tx = transaction.into_view();
        let mut tx = FundingTx::new();
        tx.update_for_self(old_tx);
        let tx = match self
            .fund(tx, request)
            .await
            .and_then(|tx| tx.into_inner().ok_or(FundingError::AbsentTx))
        {
            Ok(tx) => {
                let new_funding_tx_hash: Hash256 = tx.hash().into();
                if let Some(prev_hash) = prev_funding_tx_hash.filter(|h| *h != new_funding_tx_hash)
                {
                    let _ = self
                        .chain_actor
                        .send_message(CkbChainMessage::RemoveFundingTx(prev_hash));
                }
                tx
            }
            Err(err) => {
                let should_abort = schedule_funding_retry(
                    myself,
                    &err,
                    retry_count,
                    channel_id,
                    "fund channel",
                    move |next| {
                        FiberActorCommand::RetryUpdateChannelFunding(
                            channel_id,
                            tx_for_retry,
                            request_for_retry,
                            next,
                        )
                    },
                );
                if should_abort {
                    let phase = state
                        .store
                        .get_channel_actor_state(&channel_id)
                        .map(|channel_state| match channel_state.state {
                            ChannelState::NegotiatingFunding(_) => "NegotiatingFunding",
                            ChannelState::CollaboratingFundingTx(_) => "CollaboratingFundingTx",
                            _ => "Unknown",
                        })
                        .unwrap_or("Unknown");
                    let detail = format!(
                        "[Channel {}] Funding failed during {} phase (fund channel): {}",
                        channel_id, phase, err
                    );
                    state
                        .abort_funding_with_detail(Either::Left(channel_id), Some(detail))
                        .await;
                }
                return Ok(());
            }
        };
        if tracing::enabled!(target: "fnn::fiber::network::funding", tracing::Level::DEBUG) {
            let tx_json: ckb_jsonrpc_types::Transaction = tx.data().into();
            let tx_json = serde_json::to_string(&tx_json).unwrap_or_default();
            debug!(target: "fnn::fiber::network::funding", "Funding transaction updated on our part (attempt {}/{}): {}", retry_count + 1, FUNDING_RETRY_MAX_TOTAL_ATTEMPTS, tx_json);
        }
        state
            .send_command_to_channel(
                channel_id,
                ChannelCommand::TxCollaborationCommand(TxCollaborationCommand::TxUpdate(
                    TxUpdateCommand {
                        transaction: tx.data(),
                    },
                )),
            )
            .await?;
        Ok(())
    }

    /// Core logic for signing a funding transaction and sending TxSignatures.
    /// Used by both `SignFundingTx` (retry_count=0) and
    /// `RetrySignFundingTx` (retry_count>0).
    #[allow(clippy::too_many_arguments)]
    async fn do_sign_funding_tx(
        &self,
        myself: &FiberActorRef,
        state: &mut FiberActorState<S, C>,
        channel_id: Hash256,
        retry_count: u32,
        target: Pubkey,
        funding_tx: Transaction,
        partial_witnesses: Option<Vec<Vec<u8>>>,
    ) -> crate::Result<()> {
        // Guard against stale retries: if the channel has been aborted
        // or closed since the retry was scheduled, skip signing.
        if state.store.get_channel_actor_state(&channel_id).is_none() {
            debug!(
                "Skipping do_sign_funding_tx: channel {:?} no longer exists (likely aborted)",
                channel_id
            );
            return Ok(());
        }
        let tx_hash: Hash256 = funding_tx.calc_tx_hash().into();
        let has_partial_witnesses = partial_witnesses.is_some();
        debug!(
            "do_sign_funding_tx: channel_id={:?}, target={:?}, tx_hash={:?}, has_partial_witnesses={}, attempt={}/{}",
            channel_id,
            target,
            tx_hash,
            has_partial_witnesses,
            retry_count + 1,
            FUNDING_RETRY_MAX_TOTAL_ATTEMPTS,
        );

        // Pre-broadcast JIT: defer final funding signing until a valid preimage
        // authorizes broadcast so reconnects or memory inspection can never leak
        // complete local witnesses before preimage reveal.
        let persisted_pb = state.store.get_pre_broadcast_jit(&channel_id);
        let already_authorized = persisted_pb
            .as_ref()
            .is_some_and(|record| record.broadcast_authorized || record.broadcast_started);
        let is_unauthorized_pb = !already_authorized
            && (state.jit.is_pre_broadcast_channel(&channel_id) || persisted_pb.is_some());
        if is_unauthorized_pb {
            let guard_live_or_authorized = |state: &mut FiberActorState<S, C>| -> bool {
                let pb_committed = state
                    .store
                    .get_pre_broadcast_jit(&channel_id)
                    .is_some_and(|r| r.broadcast_authorized || r.broadcast_started);
                let ch_past_signing = state
                    .store
                    .get_channel_actor_state(&channel_id)
                    .is_some_and(|ch| {
                        matches!(
                            ch.state,
                            ChannelState::AwaitingChannelReady(_)
                                | ChannelState::ChannelReady
                                | ChannelState::ShuttingDown(_)
                                | ChannelState::Closed(_)
                        )
                    });
                if pb_committed || ch_past_signing {
                    if state
                        .store
                        .get_pre_broadcast_jit(&channel_id)
                        .is_some_and(|r| r.broadcast_authorized && !r.broadcast_started)
                    {
                        let _ = state.network.send_message(FiberActorMessage::new_command(
                            FiberActorCommand::BroadcastPreBroadcastJit(channel_id),
                        ));
                    }
                    true
                } else {
                    false
                }
            };
            if !has_partial_witnesses {
                if guard_live_or_authorized(state) {
                    warn!(
                        channel_id = ?channel_id,
                        "Ignoring unexpected pre-broadcast signing order on already-ready or authorized channel"
                    );
                    return Ok(());
                }
                let detail = format!(
                    "[Channel {}] Unexpected signing order for pre-broadcast JIT channel (expected peer TxSignatures first)",
                    channel_id
                );
                warn!("{}", detail);
                state.store.delete_pre_broadcast_jit(&channel_id);
                state.jit.remove_pre_broadcast(&channel_id);
                state
                    .abort_funding_with_detail(Either::Left(channel_id), Some(detail))
                    .await;
                return Ok(());
            }
            let Some(channel_actor) = state.channels.get(&channel_id).cloned() else {
                debug!(
                    "Skipping pre-broadcast JIT ready for channel {:?}: channel actor no longer exists",
                    channel_id
                );
                return Ok(());
            };
            let peer = persisted_pb
                .as_ref()
                .map(|r| r.peer)
                .or_else(|| state.jit.pre_broadcast_peer(&channel_id))
                .or_else(|| state.peer_channel_index.get_peer_by_channel_id(&channel_id));
            let payment_hash = persisted_pb
                .as_ref()
                .map(|r| r.payment_hash)
                .or_else(|| peer.and_then(|p| state.jit.open_payment(&p)));
            let reserve_ckb = persisted_pb
                .as_ref()
                .map(|r| r.reserve_ckb)
                .or_else(|| payment_hash.and_then(|h| state.jit.reserve_ckb_for_payment(&h)));
            let (Some(_peer), Some(payment_hash), Some(reserve_ckb)) =
                (peer, payment_hash, reserve_ckb)
            else {
                if guard_live_or_authorized(state) {
                    warn!(
                        channel_id = ?channel_id,
                        "Ignoring missing pre-broadcast metadata on already-ready or authorized channel"
                    );
                    return Ok(());
                }
                let detail = format!(
                    "[Channel {}] Pre-broadcast JIT channel missing metadata for deferred signing",
                    channel_id
                );
                warn!("{}", detail);
                state.store.delete_pre_broadcast_jit(&channel_id);
                state.jit.remove_pre_broadcast(&channel_id);
                state
                    .abort_funding_with_detail(Either::Left(channel_id), Some(detail))
                    .await;
                return Ok(());
            };
            match call_t!(
                channel_actor,
                |reply| ChannelActorMessage::Command(ChannelCommand::EnterPreBroadcastJitReady {
                    payment_hash,
                    reserve_ckb,
                    reply,
                }),
                PEER_CHANNEL_RESPONSE_TIMEOUT
            ) {
                Ok(Ok(())) => {
                    let timeout_secs = DEFAULT_JIT_PREIMAGE_TIMEOUT_SECONDS;
                    debug!(
                        channel_id = ?channel_id,
                        payment_hash = ?payment_hash,
                        reserve_ckb,
                        timeout_secs,
                        "Entered pre-broadcast JIT ready state; deferring funding signing until preimage"
                    );
                    myself.send_after(Duration::from_secs(timeout_secs), move || {
                        FiberActorMessage::new_command(FiberActorCommand::PreBroadcastJitTimeout(
                            channel_id,
                            payment_hash,
                        ))
                    });
                }
                Ok(Err(err)) => {
                    if guard_live_or_authorized(state) {
                        warn!(
                            channel_id = ?channel_id,
                            %err,
                            "Ignoring EnterPreBroadcastJitReady error on already-ready or authorized channel"
                        );
                        return Ok(());
                    }
                    let detail = format!(
                        "[Channel {}] Failed to enter pre-broadcast JIT ready: {}",
                        channel_id, err
                    );
                    warn!("{}", detail);
                    state.store.delete_pre_broadcast_jit(&channel_id);
                    state.jit.remove_pre_broadcast(&channel_id);
                    state
                        .abort_funding_with_detail(Either::Left(channel_id), Some(detail))
                        .await;
                }
                Err(err) => {
                    if guard_live_or_authorized(state) {
                        warn!(
                            channel_id = ?channel_id,
                            %err,
                            "Ignoring EnterPreBroadcastJitReady send failure on already-ready or authorized channel"
                        );
                        return Ok(());
                    }
                    let detail = format!(
                        "[Channel {}] Failed to send EnterPreBroadcastJitReady: {}",
                        channel_id, err
                    );
                    warn!("{}", detail);
                    state.store.delete_pre_broadcast_jit(&channel_id);
                    state.jit.remove_pre_broadcast(&channel_id);
                    state
                        .abort_funding_with_detail(Either::Left(channel_id), Some(detail))
                        .await;
                }
            }
            return Ok(());
        }

        let funding_tx_for_retry = funding_tx.clone();
        let partial_witnesses_for_retry = partial_witnesses.clone();

        let funding_tx = match partial_witnesses {
            Some(partial_witnesses) => funding_tx
                .into_view()
                .as_advanced_builder()
                .set_witnesses(partial_witnesses.into_iter().map(|x| x.pack()).collect())
                .build(),
            None => funding_tx.into_view(),
        };

        let mut signed_funding_tx = match call_t!(
            self.chain_actor,
            CkbChainMessage::Sign,
            DEFAULT_CHAIN_ACTOR_TIMEOUT,
            funding_tx.into()
        )
        .map_err(FundingError::from)
        .flatten()
        {
            Ok(funding_tx) => funding_tx,
            Err(err) => {
                let should_abort = schedule_funding_retry(
                    myself,
                    &err,
                    retry_count,
                    channel_id,
                    "sign funding transaction",
                    move |next| {
                        FiberActorCommand::RetrySignFundingTx(
                            target,
                            channel_id,
                            funding_tx_for_retry,
                            partial_witnesses_for_retry,
                            next,
                        )
                    },
                );
                if should_abort {
                    let detail = format!(
                        "[Channel {}] Funding failed during AwaitingTxSignatures phase (sign funding tx): {}",
                        channel_id, err
                    );
                    let abort_msg = FiberMessageWithTarget {
                        target,
                        message: FiberMessage::ChannelNormalOperation(
                            FiberChannelMessage::TxAbort(TxAbort {
                                channel_id,
                                message: b"Funding transaction signing failed".to_vec(),
                            }),
                        ),
                    };
                    myself
                        .send_message(FiberActorMessage::new_command(
                            FiberActorCommand::SendFiberMessage(abort_msg),
                        ))
                        .expect("network actor alive");
                    state
                        .abort_funding_with_detail(Either::Left(channel_id), Some(detail))
                        .await;
                }
                return Ok(());
            }
        };
        debug!(
            "Funding transaction signed (attempt {}/{}): {:?}",
            retry_count + 1,
            FUNDING_RETRY_MAX_TOTAL_ATTEMPTS,
            &signed_funding_tx
        );

        let funding_tx = signed_funding_tx.take().expect("take tx");
        let witnesses = funding_tx.witnesses();

        let Some(channel_actor) = state.channels.get(&channel_id).cloned() else {
            debug!(
                "Skipping signed funding tx for channel {:?}: channel actor no longer exists",
                channel_id
            );
            return Ok(());
        };

        match call_t!(
            channel_actor,
            |reply| ChannelActorMessage::Command(ChannelCommand::FundingTxSigned(
                funding_tx.data(),
                reply,
            )),
            PEER_CHANNEL_RESPONSE_TIMEOUT
        ) {
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                warn!(
                    "Discarding signed funding tx for channel {:?}: channel rejected FundingTxSigned: {}",
                    channel_id, err
                );
                return Ok(());
            }
            Err(err) => {
                warn!(
                    "Discarding signed funding tx for channel {:?}: failed to acknowledge FundingTxSigned: {}",
                    channel_id, err
                );
                return Ok(());
            }
        }

        if has_partial_witnesses {
            let outpoint = funding_tx
                .output_pts_iter()
                .next()
                .expect("funding tx output exists");

            myself
                .send_message(FiberActorMessage::new_event(
                    FiberActorEvent::FundingTransactionPending(
                        funding_tx.data(),
                        outpoint,
                        channel_id,
                    ),
                ))
                .expect("network actor alive");
            debug!("Fully signed funding tx {:?}", &funding_tx);
        } else {
            debug!("Partially signed funding tx {:?}", &funding_tx);
        }

        let msg = FiberMessageWithTarget {
            target,
            message: FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxSignatures(
                TxSignatures {
                    channel_id,
                    witnesses: witnesses.into_iter().map(|x| x.unpack()).collect(),
                },
            )),
        };

        let watched_inputs: Vec<OutPoint> = if has_partial_witnesses {
            funding_tx.input_pts_iter().collect()
        } else {
            Vec::new()
        };
        let only_abort_on_input_spent = state.only_abort_funding_on_input_spent(&channel_id);
        state
            .trace_tx(
                tx_hash,
                InFlightCkbTxKind::Funding(channel_id),
                watched_inputs,
                only_abort_on_input_spent,
            )
            .await?;

        myself
            .send_message(FiberActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(msg),
            ))
            .expect("network actor alive");
        Ok(())
    }

    async fn fund(
        &self,
        tx: FundingTx,
        request: FundingRequest,
    ) -> Result<FundingTx, FundingError> {
        trace!(
            "Forwarding Fund request to ckb chain actor: local_amount={}, remote_amount={}, fee_rate={}",
            request.local_amount,
            request.remote_amount,
            request.funding_fee_rate,
        );
        call_t!(
            self.chain_actor.clone(),
            CkbChainMessage::Fund,
            DEFAULT_CHAIN_ACTOR_TIMEOUT,
            tx,
            request
        )?
    }
}

/// The public Fiber node actor. Public P2P, gossip and peer-session lifecycle
/// live in this wrapper; channel/payment behavior lives in the core.
pub struct NetworkActor<S, C> {
    core: FiberActorCore<S, C>,
}

impl<S, C> NetworkActor<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    pub fn new(
        event_sender: mpsc::Sender<NetworkServiceEvent>,
        chain_actor: ActorRef<CkbChainMessage>,
        store: S,
        store_actor: Option<ActorRef<StoreActorMessage>>,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
        chain_client: C,
    ) -> Self {
        Self {
            core: FiberActorCore::new(
                event_sender,
                chain_actor,
                store,
                store_actor,
                network_graph,
                chain_client,
            ),
        }
    }

    /// Share the application's channel signing publisher with spawned channel actors.
    pub fn with_signing_events(mut self, events: crate::signing::ChannelSigningEvents) -> Self {
        self.core.signing_events = events;
        self
    }

    async fn handle_public_event(
        &self,
        myself: ActorRef<NetworkActorMessage>,
        state: &mut NetworkActorState<S, C>,
        event: PublicNetworkEvent,
    ) -> crate::Result<()> {
        match event {
            PublicNetworkEvent::PeerConnected(pubkey, session) => {
                state.on_peer_connected(pubkey, &session).await;
                myself
                    .send_message(NetworkActorMessage::new_notification(
                        NetworkServiceEvent::PeerConnected(pubkey, session.address),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                Ok(())
            }
            PublicNetworkEvent::PeerDisconnected(pubkey, session) => {
                state.on_peer_disconnected(pubkey, session.id).await;
                myself
                    .send_message(NetworkActorMessage::new_notification(
                        NetworkServiceEvent::PeerDisConnected(pubkey, session.address),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                Ok(())
            }
            PublicNetworkEvent::GossipMessageUpdates(gossip_message_updates) => {
                let mut graph = self.core.network_graph.write().await;
                graph.update_for_messages(gossip_message_updates.messages);
                debug_event!(
                    FiberActorRef::from_network(&myself),
                    "Received gossip message updates"
                );
                Ok(())
            }
            PublicNetworkEvent::InitialGraphSyncCompleted => {
                if let Some(synced_to_graph) = &mut state.public.synced_to_graph {
                    *synced_to_graph = true;
                }
                Ok(())
            }
            PublicNetworkEvent::FiberMessage(pubkey, FiberMessage::Init(init), ingress_permit) => {
                let result = state
                    .on_init_msg(myself, pubkey, init, self.core.network_graph.clone())
                    .await
                    .map_err(Error::from);
                drop(ingress_permit);
                result
            }
            PublicNetworkEvent::FiberMessage(pubkey, message, ingress_permit) => {
                let fiber = FiberActorRef::from_network(&myself);
                let result = self
                    .core
                    .handle_peer_message(fiber, &mut state.fiber, pubkey, message)
                    .await;
                drop(ingress_permit);
                if matches!(result, Ok(FiberMessageDisposition::UnknownChannel)) {
                    let banned = state.record_invalid_peer_message(pubkey);
                    if banned {
                        state.disconnect_peer_for_message_policy(pubkey).await;
                    }
                }
                result.map(|_| ())
            }
        }
    }

    async fn handle_public_command(
        &self,
        myself: ActorRef<NetworkActorMessage>,
        state: &mut NetworkActorState<S, C>,
        command: PublicNetworkCommand,
    ) -> crate::Result<()> {
        match command {
            PublicNetworkCommand::ConnectPeer(addr, save, source, rpc_reply) => {
                let control = state.public.control.clone();
                if matches!(source, PeerConnectSource::Manual) {
                    state.resume_peer_auto_reconnect_by_address(&addr);
                }
                if save {
                    state.enqueue_peer_address_to_save(addr.clone());
                }
                match control.dial(addr, TargetProtocol::All).await {
                    Ok(()) => {
                        if let Some(reply) = rpc_reply {
                            let _ = reply.send(Ok(()));
                        }
                    }
                    Err(err) => {
                        if let Some(reply) = rpc_reply {
                            let _ = reply.send(Err(err.to_string()));
                        }
                        return Err(err.into());
                    }
                }
                Ok(())
            }
            PublicNetworkCommand::ConnectPeerWithPubkey(pubkey, addr_type, source, reply) => {
                let control = state.public.control.clone();
                let addresses = state.get_peer_addresses_by_pubkey(&pubkey);
                let has_known_addresses = !addresses.is_empty();
                let Some(addr) = select_connect_peer_address(addresses, addr_type) else {
                    let err = if let Some(transport) = addr_type {
                        Error::NoMatchingAddress(pubkey, transport)
                    } else if has_known_addresses {
                        Error::NoSupportedAddress(pubkey)
                    } else {
                        Error::PeerNotFound(pubkey)
                    };
                    let _ = reply.send(Err(err.to_string()));
                    return Ok(());
                };
                if matches!(source, PeerConnectSource::Manual) {
                    state.resume_peer_auto_reconnect(pubkey);
                }
                match control.dial(addr, TargetProtocol::All).await {
                    Ok(()) => {
                        let _ = reply.send(Ok(()));
                    }
                    Err(err) => {
                        let _ = reply.send(Err(err.to_string()));
                    }
                }
                Ok(())
            }
            PublicNetworkCommand::DisconnectPeer(pubkey, reason, reply) => {
                let session = state
                    .public
                    .peer_session_map
                    .get(&pubkey)
                    .map(|peer| peer.session_id);
                if matches!(reason, PeerDisconnectReason::Requested) {
                    state.public.peer_reconnect_backoff_attempts.remove(&pubkey);
                    state.public.requested_disconnect_peers.insert(pubkey);
                }
                if let Some(session) = session {
                    debug!(
                        "Disconnecting peer {:?} session {:?} with reason {:?}",
                        &pubkey, &session, &reason
                    );
                    state.public.control.disconnect(session).await?;
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                } else if let Some(reply) = reply {
                    let _ = reply.send(Err(format!("peer {:?} is not connected", pubkey)));
                }
                Ok(())
            }
            PublicNetworkCommand::SeedPeerReconnectBackoff(peer_id, trigger) => {
                state.seed_peer_reconnect_backoff_if_needed(&peer_id, trigger);
                Ok(())
            }
            PublicNetworkCommand::PeerReconnectBackoffTick(peer_id, attempt) => {
                let Some(pubkey) = state.fiber.peer_channel_index.get_pubkey(&peer_id) else {
                    debug_event!(
                        FiberActorRef::from_network(&myself),
                        "PeerReconnectBackoffSkippedNoDirectChannel"
                    );
                    return Ok(());
                };
                if state.public.peer_session_map.contains_key(&pubkey) {
                    state.public.peer_reconnect_backoff_attempts.remove(&pubkey);
                    return Ok(());
                }
                if state.public.requested_disconnect_peers.contains(&pubkey) {
                    state.public.peer_reconnect_backoff_attempts.remove(&pubkey);
                    debug_event!(
                        FiberActorRef::from_network(&myself),
                        "PeerReconnectBackoffSkippedRequested"
                    );
                    return Ok(());
                }
                let Some(current_attempt) = state
                    .public
                    .peer_reconnect_backoff_attempts
                    .get(&pubkey)
                    .copied()
                else {
                    return Ok(());
                };
                if current_attempt != attempt {
                    return Ok(());
                }
                debug_event!(
                    FiberActorRef::from_network(&myself),
                    "PeerReconnectBackoffAttempt"
                );
                let addresses = state.get_peer_addresses_by_pubkey(&pubkey);
                if let Some(addr) = addresses.iter().choose(&mut rand::rng()) {
                    myself
                        .send_message(NetworkActorMessage::new_command(
                            PublicNetworkCommand::ConnectPeer(
                                addr.clone(),
                                false,
                                PeerConnectSource::Automatic,
                                None,
                            ),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
                let next_attempt = current_attempt.saturating_add(1);
                state
                    .public
                    .peer_reconnect_backoff_attempts
                    .insert(pubkey, next_attempt);
                state
                    .fiber
                    .schedule_peer_reconnect_backoff(peer_id, next_attempt);
                Ok(())
            }
            PublicNetworkCommand::SavePeerAddress(addr) => {
                state.enqueue_peer_address_to_save(addr);
                Ok(())
            }
            PublicNetworkCommand::RemovePendingSavePeerAddress(peer_id) => {
                state.public.pending_save_peer_addresses.remove(&peer_id);
                Ok(())
            }
            PublicNetworkCommand::MaintainConnections => {
                self.maintain_public_connections(myself, state).await;
                Ok(())
            }
            PublicNetworkCommand::CheckPeerInit(pubkey, session_id) => {
                if state
                    .public
                    .peer_session_map
                    .get(&pubkey)
                    .is_some_and(|session| {
                        session.session_id == session_id && session.features.is_none()
                    })
                {
                    state
                        .fiber
                        .network
                        .send_public_command(PublicNetworkCommand::DisconnectPeer(
                            pubkey,
                            PeerDisconnectReason::InitMessageTimeout,
                            None,
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
                Ok(())
            }
            PublicNetworkCommand::ReestablishChannels(pubkey, session_id, mut channel_ids) => {
                if !matches!(
                    state.public.peer_session_map.get(&pubkey),
                    Some(peer) if peer.session_id == session_id && peer.features.is_some()
                ) {
                    debug!(
                        peer = format!("{pubkey:?}"),
                        session = format!("{session_id:?}"),
                        "Dropping stale channel reestablishment continuation"
                    );
                    return Ok(());
                }
                if let Some(channel_id) = channel_ids.pop() {
                    if let Err(err) = state.fiber.reestablish_channel(channel_id).await {
                        error!("Failed to reestablish channel {:x}: {:?}", channel_id, err);
                    }
                }
                if !channel_ids.is_empty() {
                    myself.send_after(CHANNEL_REESTABLISH_INTERVAL, move || {
                        NetworkActorMessage::new_command(PublicNetworkCommand::ReestablishChannels(
                            pubkey,
                            session_id,
                            channel_ids,
                        ))
                    });
                }
                Ok(())
            }
            PublicNetworkCommand::BroadcastMessages(message) => {
                if let Some(gossip_actor) = state.public.gossip_actor.as_ref() {
                    gossip_actor
                        .send_message(GossipActorMessage::TryBroadcastMessages(message))
                        .expect(ASSUME_GOSSIP_ACTOR_ALIVE);
                } else {
                    debug!("Gossip actor is not available, skipping broadcast message");
                }
                Ok(())
            }
            PublicNetworkCommand::BroadcastLocalInfo(LocalInfoKind::NodeAnnouncement) => {
                if let Some(message) = state.get_or_create_new_node_announcement_message() {
                    myself
                        .send_message(NetworkActorMessage::new_command(
                            PublicNetworkCommand::BroadcastMessages(vec![
                                BroadcastMessageWithTimestamp::NodeAnnouncement(message),
                            ]),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
                Ok(())
            }
            PublicNetworkCommand::NodeInfo(_, rpc) => {
                let response = NodeInfoResponse {
                    node_name: state.public.node_name,
                    node_id: state.fiber.get_public_key(),
                    features: state.fiber.features.clone(),
                    addresses: state.public.announced_addrs.clone(),
                    chain_hash: get_chain_hash(),
                    open_channel_auto_accept_min_ckb_funding_amount: state
                        .fiber
                        .open_channel_auto_accept_min_ckb_funding_amount,
                    auto_accept_channel_ckb_funding_amount: state
                        .fiber
                        .auto_accept_channel_ckb_funding_amount,
                    tlc_expiry_delta: state.fiber.tlc_expiry_delta,
                    tlc_min_value: state.fiber.tlc_min_value,
                    tlc_fee_proportional_millionths: state.fiber.tlc_fee_proportional_millionths,
                    channel_count: state.fiber.channels.len() as u32,
                    pending_channel_count: state.fiber.pending_channels.len() as u32,
                    peers_count: state.public.peer_session_map.len() as u32,
                    synced_to_graph: state.public.synced_to_graph,
                    udt_cfg_infos: get_udt_whitelist(),
                };
                let _ = rpc.send(Ok(response));
                Ok(())
            }
            PublicNetworkCommand::ListPeers(_, rpc) => {
                let peers = state
                    .public
                    .peer_session_map
                    .iter()
                    .map(|(pubkey, peer)| PeerInfo {
                        pubkey: *pubkey,
                        address: peer.address.clone(),
                    })
                    .collect();
                let _ = rpc.send(Ok(peers));
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            PublicNetworkCommand::SetDeliveryPort(port) => {
                state.fiber.delivery_port = Some(port);
                let deferred =
                    std::mem::take(&mut state.fiber.deferred_hosted_trampoline_settlements);
                for session_key in deferred {
                    state
                        .fiber
                        .resolve_trampoline_upstream(
                            FiberActorRef::from_network(&myself),
                            session_key,
                            None,
                        )
                        .await;
                }
                Ok(())
            }
            #[cfg(any(debug_assertions, feature = "bench"))]
            PublicNetworkCommand::UpdateFeatures(features) => {
                state.fiber.features = features;
                state.public.last_node_announcement_message = None;
                myself
                    .send_message(NetworkActorMessage::new_command(
                        PublicNetworkCommand::BroadcastLocalInfo(LocalInfoKind::NodeAnnouncement),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                Ok(())
            }
        }
    }

    async fn maintain_public_connections(
        &self,
        myself: ActorRef<NetworkActorMessage>,
        state: &mut NetworkActorState<S, C>,
    ) {
        debug!("Trying to connect to peers with mutual channels");
        for (pubkey, channel_id, channel_state) in self.core.store.get_channel_states(None) {
            if state.fiber.is_peer_available(&pubkey)
                || state.public.requested_disconnect_peers.contains(&pubkey)
            {
                continue;
            }
            let addresses = state.get_peer_addresses_by_pubkey(&pubkey);
            debug!(
                "Reconnecting channel {:x} peers {:?} in state {:?} with addresses {:?}",
                channel_id, pubkey, channel_state, addresses
            );
            if let Some(addr) = addresses.iter().choose(&mut rand::rng()) {
                myself
                    .send_message(NetworkActorMessage::new_command(
                        PublicNetworkCommand::ConnectPeer(
                            addr.clone(),
                            false,
                            PeerConnectSource::Automatic,
                            None,
                        ),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }
        }

        let inbound_no_channel_peers = state.inbound_no_channel_peers_in_connected_order();
        let num_outbound_peers = state.num_of_outbound_peers();
        debug!(
            "Maintaining network connections ticked: current num inbound no-channel peers {}, current num outbound peers {}",
            inbound_no_channel_peers.len(), num_outbound_peers
        );
        if num_outbound_peers >= state.public.min_outbound_peers {
            return;
        }

        let (saved_peers, graph_peers) = {
            let graph = self.core.network_graph.read().await;
            let count = state.public.min_outbound_peers - num_outbound_peers;
            let graph_count = graph.num_of_nodes();
            let saved_count = state.public.state_to_be_persisted.num_of_saved_nodes();
            let total = graph_count + saved_count;
            if total == 0 {
                return;
            }
            let from_saved = count * saved_count / total;
            (
                state
                    .public
                    .state_to_be_persisted
                    .sample_n_peers_to_connect(from_saved),
                graph.sample_n_peers_to_connect(count - from_saved),
            )
        };

        let mut rng = rand::rng();
        for (pubkey, addresses) in saved_peers.into_iter().chain(graph_peers) {
            if state.public.peer_session_map.contains_key(&pubkey)
                || state.public.requested_disconnect_peers.contains(&pubkey)
            {
                continue;
            }
            if let Some(addr) = addresses.choose(&mut rng) {
                state
                    .fiber
                    .network
                    .send_public_command(PublicNetworkCommand::ConnectPeer(
                        addr.clone(),
                        false,
                        PeerConnectSource::Automatic,
                        None,
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingRemoveTlcKind {
    Fail,
    Fulfill,
}

pub struct FiberActorState<S, C> {
    signing_events: crate::signing::ChannelSigningEvents,
    store: S,
    // Keep the configured network available for both public and hosted payment validation.
    currency: Currency,
    store_actor: Option<ActorRef<StoreActorMessage>>,
    // We need to keep private key here in order to sign node announcement messages.
    private_key: Privkey,
    // This is the entropy used to generate various random values.
    // Must be kept secret.
    // TODO: Maybe we should abstract this into a separate trait.
    entropy: [u8; 32],
    // The default lock script to be used when closing a channel, may be overridden by the shutdown command.
    default_shutdown_script: Script,
    network: FiberActorRef,
    // Outbound transport capabilities required by channel/payment logic. Public peer metadata,
    // admission policy and reconnect state remain in `PublicNetworkRuntimeState`.
    p2p_peers: HashMap<Pubkey, P2pFiberPeer>,
    p2p_peer_features: HashMap<Pubkey, FeatureVector>,
    p2p_peer_ips: HashMap<Pubkey, IpAddr>,
    in_process_peers: HashMap<Pubkey, InProcessPeer>,
    peer_channel_index: PeerChannelIndex,
    channels: HashMap<Hash256, ActorRef<ChannelActorMessage>>,
    // Channels funding lock script cache
    channels_funding_lock_script_cache: HashMap<Hash256, Script>,
    // Outpoint to channel id mapping for channels that have reached ChannelReady.
    // Keep this mapping across transient disconnects so retries / reconnect flows can still
    // resolve a channel id while the actor is offline or syncing.
    outpoint_channel_map: HashMap<OutPoint, Hash256>,
    // Channels in this hashmap are pending for acceptance. The user needs to
    // issue an AcceptChannelCommand with the amount of funding to accept the channel.
    to_be_accepted_channels: ToBeAcceptedChannels,
    // Durable inbound WaitingForPeer opening records left orphaned across restart (id -> created_at),
    // tracked in memory so pruning them stays O(pending) rather than rescanning all open records.
    orphaned_inbound_offers: HashMap<Hash256, u64>,
    // Channels in this hashmap are pending for funding transaction confirmation.
    pending_channels: HashMap<OutPoint, Hash256>,
    // Used to broadcast and query network info.
    chain_actor: ActorRef<CkbChainMessage>,
    // Used to query on-chain info.
    chain_client: C,
    // If the other party funding more than this amount, we will automatically accept the channel.
    open_channel_auto_accept_min_ckb_funding_amount: u64,
    // The default amount of CKB to be funded when auto accepting a channel.
    auto_accept_channel_ckb_funding_amount: u64,
    pending_channels_number_limit: usize,
    // The default expiry delta to forward tlcs.
    tlc_expiry_delta: u64,
    // The default tlc min and max value of tlcs to be accepted.
    tlc_min_value: u128,
    // The default tlc fee proportional millionths to be used when auto accepting a channel.
    tlc_fee_proportional_millionths: u128,
    // The features of the node, used to indicate the capabilities of the node.
    features: FeatureVector,
    channel_ephemeral_config: ChannelEphemeralConfig,

    // Inflight payment actors
    inflight_payments: HashMap<PaymentSessionKey, ActorRef<PaymentActorMessage>>,
    // Startup-only MPP parts that can be replaced when a usable channel returns.
    pending_mpp_recoveries: HashSet<PaymentSessionKey>,
    // Recoverable MPP sessions awaiting `PaymentTlcUpdated` after `CompleteClosedLocalAdd`
    // drains a closed channel's queued `AddTlc` so live payments are never pulled into
    // `pending_mpp_recoveries` by ordinary `PaymentTlcUpdated` events.
    pending_closed_add_mpp_recoveries: HashSet<PaymentSessionKey>,
    last_mpp_recovery_scan: Option<u64>,
    mpp_recovery_trailing_scheduled: bool,
    // Final trampoline payments that still have an unresolved upstream TLC, indexed by channel.
    pending_trampoline_settlements: HashMap<Hash256, HashSet<PaymentSessionKey>>,
    // Pending replies for external funding channel requests, keyed by the
    // opening's current channel id (temporary before AcceptChannel, final after).
    // All callers of the same tenant channel opening share its frozen result.
    pending_tenant_opening_replies: HashMap<
        Hash256,
        Vec<RpcReplyPort<Result<fiber_json_types::OpenChannelWithExternalFundingResult, String>>>,
    >,
    pending_external_funding_replies:
        HashMap<Hash256, RpcReplyPort<Result<OpenChannelWithExternalFundingResponse, String>>>,

    last_channel_ready_scan: HashMap<OutPoint, u64>,
    pending_channel_ready_retry_scans: HashSet<OutPoint>,
    // RemoveTlc commands awaiting a live ChannelActor response.
    pending_remove_tlcs: HashMap<(Hash256, u64), PendingRemoveTlcKind>,
    // Active in-flight CKB tx tracers by tx_hash. Stores actor refs so
    // send_tx can upgrade a trace-only actor with the actual transaction.
    inflight_tracers: HashMap<Hash256, ActorRef<InFlightCkbTxActorMessage>>,
    // Deduplicate cooperative `NetworkServiceEvent::ChannelClosed` publications per (channel, tx).
    published_channel_closed: HashSet<(Hash256, Byte32)>,
    // Optional trampoline-delivery policy. This is data-plane behavior rather than
    // public P2P runtime state, and is absent for ordinary nodes and hosted tenants.
    #[cfg(not(target_arch = "wasm32"))]
    delivery_port: Option<Arc<dyn HostedDeliveryPort>>,
    // Scoped hosted trampoline settlements observed before SetDeliveryPort arrived.
    #[cfg(not(target_arch = "wasm32"))]
    deferred_hosted_trampoline_settlements: HashSet<PaymentSessionKey>,
    // Monotonic counter incremented on hosted tenant activity so two-phase eviction
    // aborts if any peer message, event, notification, or command runs mid-check.
    #[cfg(not(target_arch = "wasm32"))]
    hosted_activity_epoch: u64,
    #[cfg(test)]
    test_state: tests::TestState,
    jit: JitSession,
    jit_retry_delay_ms: HashMap<Hash256, u64>,
    jit_retry_armed: HashSet<Hash256>,
    jit_fee_probe_states: HashMap<PaymentSessionKey, JitFeeProbeState>,
    jit_offline_hold_timers: HashMap<
        Hash256,
        ractor::concurrency::JoinHandle<Result<(), ractor::MessagingErr<FiberActorMessage>>>,
    >,
    trampoline_probe_failures: HashMap<Pubkey, VecDeque<u64>>,
    jit_rejection_probe_failures: HashMap<Pubkey, VecDeque<u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreBroadcastAbandonOutcome {
    Abandoned,
    Forbidden,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreBroadcastAbortOutcome {
    Aborted,
    Authorized,
    RetryLater,
}

#[derive(Debug, Clone)]
pub struct ConnectedPeer {
    pub session_id: SessionId,
    pub session_type: SessionType,
    pub address: Multiaddr,
    pub features: Option<FeatureVector>,
}

#[derive(Clone, Debug)]
struct InProcessPeer {
    actor: FiberActorRef,
    features: FeatureVector,
}

#[derive(Clone)]
struct P2pFiberPeer {
    control: ServiceAsyncControl,
    session_id: SessionId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FiberMessageDisposition {
    Processed,
    UnknownChannel,
}

/// Work that must drain before a hosted tenant runtime can be safely stopped.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct HostedTenantActivity {
    pub inflight_payments: usize,
    pub active_tlcs: usize,
    pub pending_channel_operations: usize,
}

#[cfg(not(target_arch = "wasm32"))]
impl HostedTenantActivity {
    pub fn is_idle(self) -> bool {
        self.inflight_payments == 0 && self.active_tlcs == 0 && self.pending_channel_operations == 0
    }
}

/// Three-state atomic linearization gate coordinating hosted tenant eviction
/// between `TenantSupervisor` and `HostedTenantActor`.
///
/// Exactly one side can win the transition out of `PENDING`:
/// - `try_cancel()` transitions `PENDING -> CANCELLED` so a timed-out or dropped
///   eviction request can never stop the actor later (even after a new RPC lease).
/// - `try_accept()` transitions `PENDING -> ACCEPTED` so if the actor commits to
///   stopping right at the timeout boundary, the supervisor sees `try_cancel() == false`
///   and finishes teardown cleanup consistently.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Debug, Default)]
pub struct HostedTenantEvictionGate {
    state: std::sync::atomic::AtomicU8,
}

#[cfg(not(target_arch = "wasm32"))]
impl HostedTenantEvictionGate {
    const PENDING: u8 = 0;
    const CANCELLED: u8 = 1;
    const ACCEPTED: u8 = 2;

    /// Creates a new eviction gate in the pending state.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` if the caller has already cancelled this eviction attempt.
    pub fn is_cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == Self::CANCELLED
    }

    /// Transitions `PENDING -> CANCELLED`. Returns `true` if eviction is cancelled
    /// (including if already cancelled), or `false` if the actor already won `ACCEPTED`.
    pub fn try_cancel(&self) -> bool {
        match self.state.compare_exchange(
            Self::PENDING,
            Self::CANCELLED,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => true,
            Err(current) => current == Self::CANCELLED,
        }
    }

    /// Transitions `PENDING -> ACCEPTED`. Returns `true` iff this call won ownership
    /// to stop the actor.
    pub fn try_accept(&self) -> bool {
        self.state
            .compare_exchange(
                Self::PENDING,
                Self::ACCEPTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

pub struct NetworkActorState<S, C> {
    fiber: FiberActorState<S, C>,
    public: PublicNetworkRuntimeState,
}

impl<S, C> NetworkActorState<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    fn get_or_create_new_node_announcement_message(&mut self) -> Option<NodeAnnouncement> {
        if self.public.announced_addrs.is_empty() {
            debug!("Skipping node announcement because no announced address is configured");
            self.public.last_node_announcement_message = None;
            return None;
        }

        let now = now_timestamp_as_millis_u64();
        match self.public.last_node_announcement_message {
            Some(ref message) if now.saturating_sub(message.timestamp) < 3600 * 1000 => {
                debug!("Returning old node announcement message as it is still valid");
            }
            _ => {
                let announcement = NodeAnnouncement::new_signed(
                    self.public.node_name.unwrap_or_default(),
                    self.fiber.features.clone(),
                    self.public.announced_addrs.clone(),
                    &self.fiber.private_key,
                    get_chain_hash(),
                    now,
                    self.fiber.open_channel_auto_accept_min_ckb_funding_amount,
                    get_udt_whitelist(),
                    env!("CARGO_PKG_VERSION").to_string(),
                );
                let encoded_len = super::gossip::broadcast_message_encoded_len(
                    &fiber_types::BroadcastMessage::NodeAnnouncement(announcement.clone()),
                );
                if encoded_len > fiber_types::MAX_NODE_ANNOUNCEMENT_BYTES {
                    error!(
                        encoded_len,
                        max_encoded_len = fiber_types::MAX_NODE_ANNOUNCEMENT_BYTES,
                        "Cannot publish node announcement: configured addresses or UDT list is too large"
                    );
                    self.public.last_node_announcement_message = None;
                    return None;
                }
                debug!(
                    "Created new node announcement message: {:?}, previous {:?}",
                    &announcement, self.public.last_node_announcement_message
                );
                self.public.last_node_announcement_message = Some(announcement);
            }
        }
        self.public.last_node_announcement_message.clone()
    }

    fn session_has_channels(&self, session_id: &SessionId) -> bool {
        self.public
            .peer_session_map
            .iter()
            .find_map(|(pubkey, peer)| (peer.session_id == *session_id).then_some(pubkey))
            .is_some_and(|pubkey| self.fiber.peer_channel_index.has_channels(pubkey))
    }

    fn inbound_no_channel_peers_in_connected_order(&self) -> Vec<(Pubkey, SessionId)> {
        let mut peers = self
            .public
            .peer_session_map
            .iter()
            .filter_map(|(pubkey, peer)| {
                (peer.session_type == SessionType::Inbound
                    && !self.session_has_channels(&peer.session_id))
                .then_some((*pubkey, peer.session_id))
            })
            .collect::<Vec<_>>();
        peers.sort_by_key(|(_, session_id)| *session_id);
        peers
    }

    async fn enforce_inbound_peer_budget(&mut self) {
        let mut peers = self.inbound_no_channel_peers_in_connected_order();
        if peers.len() <= self.public.max_inbound_peers {
            return;
        }
        // Evict non-protected newest inbound no-channel peers first. Cap JIT eviction
        // protection per IP bucket (oldest first) and globally so Sybil registrations
        // cannot invert eviction priority against honest peers.
        const MAX_PROTECTED_JIT_PEERS_PER_IP: usize = 2;
        let max_total_protected = self.public.max_inbound_peers / 2;
        let mut protected_per_bucket: HashMap<IpBucket, usize> = HashMap::new();
        let mut total_protected = 0usize;
        let mut protected_peers = HashSet::new();
        for (pubkey, _) in &peers {
            if total_protected >= max_total_protected {
                break;
            }
            if self.fiber.jit.has_registration(pubkey) {
                let bucket = self
                    .fiber
                    .jit
                    .registration_bucket(pubkey)
                    .unwrap_or_else(|| {
                        IpBucket::from_opt(self.fiber.p2p_peer_ips.get(pubkey).copied())
                    });
                let count = protected_per_bucket.entry(bucket).or_insert(0);
                if *count < MAX_PROTECTED_JIT_PEERS_PER_IP {
                    *count += 1;
                    total_protected += 1;
                    protected_peers.insert(*pubkey);
                }
            }
        }
        peers.sort_by_key(|(pubkey, session_id)| {
            (
                protected_peers.contains(pubkey),
                std::cmp::Reverse(*session_id),
            )
        });
        let excess = peers.len() - self.public.max_inbound_peers;
        for (pubkey, session_id) in peers.into_iter().take(excess) {
            debug!(
                "Disconnecting inbound no-channel peer {:?} on session {:?} immediately after connect",
                pubkey, session_id
            );
            match self.public.control.disconnect(session_id).await {
                Ok(()) => {
                    // Run full disconnect cleanup immediately so `p2p_peers`, `p2p_peer_features`,
                    // `peer_message_policy`, and `to_be_accepted_channels` do not leak when
                    // Tentacle's async `PeerDisconnected` event arrives later.
                    self.on_peer_disconnected(pubkey, session_id).await;
                }
                Err(err) => error!(
                    "Failed to disconnect inbound no-channel peer {:?} on session {:?}: {}",
                    pubkey, session_id, err
                ),
            }
        }
    }

    fn num_of_outbound_peers(&self) -> usize {
        self.public
            .peer_session_map
            .values()
            .filter(|peer| peer.session_type == SessionType::Outbound)
            .count()
    }

    fn get_connected_peer_pubkey(&self, peer_id: &PeerId) -> Option<Pubkey> {
        self.public.peer_session_map.keys().find_map(|pubkey| {
            let peer_pubkey = super::types::pubkey_to_tentacle(*pubkey);
            (PeerId::from_public_key(&peer_pubkey) == *peer_id).then_some(*pubkey)
        })
    }

    fn get_known_peer_pubkey(&self, peer_id: &PeerId) -> Option<Pubkey> {
        self.fiber
            .peer_channel_index
            .get_pubkey(peer_id)
            .or_else(|| self.get_connected_peer_pubkey(peer_id))
    }

    fn resume_peer_auto_reconnect(&mut self, pubkey: Pubkey) {
        self.public.requested_disconnect_peers.remove(&pubkey);
        self.public.peer_reconnect_backoff_attempts.remove(&pubkey);
    }

    fn resume_peer_auto_reconnect_by_address(&mut self, address: &Multiaddr) {
        let Some(peer_id) = extract_peer_id(address) else {
            return;
        };
        if let Some(pubkey) = self.get_known_peer_pubkey(&peer_id) {
            self.resume_peer_auto_reconnect(pubkey);
        }
    }

    fn get_peer_addresses_by_pubkey(&self, pubkey: &Pubkey) -> HashSet<Multiaddr> {
        self.fiber
            .store
            .get_latest_node_announcement(pubkey)
            .map(|announcement| announcement.addresses)
            .unwrap_or_default()
            .into_iter()
            .chain(self.public.state_to_be_persisted.get_peer_addresses(pubkey))
            .collect()
    }

    fn persist_state(&self) {
        self.fiber.store.insert_network_actor_state(
            &self.fiber.get_public_key(),
            self.public.state_to_be_persisted.clone(),
        );
    }

    fn save_peer_address(&mut self, pubkey: Pubkey, address: Multiaddr) -> bool {
        if self
            .public
            .state_to_be_persisted
            .save_peer_address(pubkey, address)
        {
            self.persist_state();
            true
        } else {
            false
        }
    }

    fn enqueue_peer_address_to_save(&mut self, address: Multiaddr) {
        let Some(peer_id) = extract_peer_id(&address) else {
            error!(
                "Failed to save address to peer store: unable to extract peer id from address {:?}",
                address
            );
            return;
        };
        if let Some(pubkey) = self.get_connected_peer_pubkey(&peer_id) {
            debug!("Saved peer {:?} with address {:?}", pubkey, address);
            self.save_peer_address(pubkey, address);
            return;
        }
        let pending = self
            .public
            .pending_save_peer_addresses
            .entry(peer_id)
            .or_default();
        if !pending.contains(&address) {
            pending.push(address.clone());
            debug!(
                "Queued peer address {:?} for persistence after handshake",
                address
            );
        }
    }

    fn seed_peer_reconnect_backoff_if_needed(
        &mut self,
        peer_id: &PeerId,
        trigger: PeerReconnectTrigger,
    ) {
        if !self.public.enable_peer_reconnect_backoff {
            debug_event!(self.fiber.network, "PeerReconnectBackoffSkippedDisabled");
            return;
        }
        let Some(pubkey) = self.fiber.peer_channel_index.get_pubkey(peer_id) else {
            debug_event!(
                self.fiber.network,
                "PeerReconnectBackoffSkippedNoDirectChannel"
            );
            return;
        };
        if self.public.requested_disconnect_peers.contains(&pubkey) {
            debug_event!(self.fiber.network, "PeerReconnectBackoffSkippedRequested");
            return;
        }
        if self.public.peer_session_map.contains_key(&pubkey)
            || self
                .public
                .peer_reconnect_backoff_attempts
                .contains_key(&pubkey)
        {
            return;
        }
        self.public
            .peer_reconnect_backoff_attempts
            .insert(pubkey, 0);
        match trigger {
            PeerReconnectTrigger::Disconnected => {
                debug_event!(self.fiber.network, "PeerReconnectBackoffSeededByDisconnect");
            }
            PeerReconnectTrigger::DialError => {
                debug_event!(self.fiber.network, "PeerReconnectBackoffSeededByDialError");
            }
        }
        self.fiber
            .schedule_peer_reconnect_backoff(peer_id.clone(), 0);
    }

    async fn on_peer_connected(&mut self, remote_pubkey: Pubkey, session: &SessionContext) {
        debug!("Peer {:?} connected", remote_pubkey);
        self.fiber.p2p_peers.insert(
            remote_pubkey,
            P2pFiberPeer {
                control: self.public.control.clone(),
                session_id: session.id,
            },
        );
        self.fiber.p2p_peer_features.remove(&remote_pubkey);
        self.fiber.p2p_peer_ips.remove(&remote_pubkey);
        self.fiber
            .jit
            .clear_offline_hold_waking_for_peer(&remote_pubkey);
        if self.fiber.jit.clear_session(remote_pubkey) {
            debug_event!(self.fiber.network, "JitChannelUnregistered");
        }
        self.public.peer_session_map.insert(
            remote_pubkey,
            ConnectedPeer {
                session_id: session.id,
                session_type: session.ty,
                address: session.address.clone(),
                features: None,
            },
        );
        self.public
            .peer_reconnect_backoff_attempts
            .remove(&remote_pubkey);
        let peer_id = PeerId::from_public_key(&super::types::pubkey_to_tentacle(remote_pubkey));
        if let Some(addresses) = self.public.pending_save_peer_addresses.remove(&peer_id) {
            let mut changed = false;
            for address in addresses {
                changed |= self
                    .public
                    .state_to_be_persisted
                    .save_peer_address(remote_pubkey, address);
            }
            if changed {
                self.persist_state();
            }
        }

        self.enforce_inbound_peer_budget().await;
        if !matches!(
            self.public.peer_session_map.get(&remote_pubkey),
            Some(peer) if peer.session_id == session.id
        ) {
            self.fiber.p2p_peers.remove(&remote_pubkey);
            debug!(
                "Peer {:?} session {:?} was disconnected by inbound peer admission control",
                remote_pubkey, session.id
            );
            return;
        }
        if self.public.auto_announce {
            if let Some(message) = self.get_or_create_new_node_announcement_message() {
                debug!(
                    "Auto announcing our node to peer {:?} (message: {:?})",
                    remote_pubkey, &message
                );
                let _ = self.fiber.network.send_public_command(
                    PublicNetworkCommand::BroadcastMessages(vec![
                        BroadcastMessageWithTimestamp::NodeAnnouncement(message),
                    ]),
                );
            }
        } else {
            debug!(
                "Auto announcing is disabled, skipping node announcement to peer {:?}",
                remote_pubkey
            );
        }
        self.fiber
            .send_fiber_message(
                &remote_pubkey,
                FiberMessage::init(Init {
                    features: self.fiber.features.clone(),
                    chain_hash: get_chain_hash(),
                }),
            )
            .await
            .expect("send Init message to peer must succeed");
        let session_id = session.id;
        self.fiber
            .network
            .send_public_after(CHECK_PEER_INIT_INTERVAL, move || {
                PublicNetworkCommand::CheckPeerInit(remote_pubkey, session_id)
            });
    }

    async fn on_peer_disconnected(&mut self, pubkey: Pubkey, session_id: SessionId) {
        debug!("Peer {pubkey:?} disconnected on session {session_id:?}");
        let Some(current_peer) = self.public.peer_session_map.get(&pubkey).cloned() else {
            // Unconditionally clear buffered pre-Init registrations even when inbound
            // eviction already removed the session map entry.
            self.fiber.jit.take_pending_registers(&pubkey);
            debug!("Ignoring disconnect for peer {pubkey:?} on unknown session {session_id:?}");
            return;
        };
        if current_peer.session_id != session_id {
            debug!(
                "Ignoring stale disconnect for peer {pubkey:?}: old session {session_id:?}, current session {:?}",
                current_peer.session_id
            );
            return;
        }
        self.public.peer_session_map.remove(&pubkey);
        self.fiber.p2p_peers.remove(&pubkey);
        self.fiber.p2p_peer_features.remove(&pubkey);
        let disconnected_ip = self.fiber.p2p_peer_ips.remove(&pubkey);
        let disconnected_bucket = IpBucket::from_opt(disconnected_ip);
        self.public
            .peer_message_policy
            .lock()
            .expect("peer message policy lock")
            .on_disconnected(&pubkey, now_timestamp_as_millis_u64());
        if self.fiber.in_process_peers.contains_key(&pubkey) {
            return;
        }
        if let Some(channel_ids) = self.fiber.peer_channel_index.get_channels(&pubkey) {
            for channel_id in channel_ids {
                if let Some(channel) = self.fiber.channels.get(&channel_id) {
                    if let Err(err) = channel
                        .send_message(ChannelActorMessage::Event(ChannelEvent::PeerDisconnected))
                    {
                        error!("Failed to send PeerDisconnected event to channel actor: {err:?}");
                    }
                }
            }
        }
        let failed_channels = self
            .fiber
            .to_be_accepted_channels
            .map
            .iter()
            .filter(|(_, (peer_pubkey, _))| *peer_pubkey == pubkey)
            .map(|(channel_id, _)| *channel_id)
            .collect::<Vec<_>>();
        for channel_id in failed_channels {
            self.fiber.store.delete_channel_open_record(&channel_id);
            self.fiber.to_be_accepted_channels.remove(&channel_id);
            self.fiber.orphaned_inbound_offers.remove(&channel_id);
        }
        self.fiber
            .on_jit_peer_disconnected(pubkey, disconnected_bucket)
            .await;
        let peer_id = PeerId::from_public_key(&super::types::pubkey_to_tentacle(pubkey));
        if self.public.requested_disconnect_peers.contains(&pubkey) {
            debug_event!(self.fiber.network, "PeerReconnectBackoffSkippedRequested");
            return;
        }
        self.seed_peer_reconnect_backoff_if_needed(&peer_id, PeerReconnectTrigger::Disconnected);
    }

    fn record_invalid_peer_message(&self, pubkey: Pubkey) -> bool {
        self.public
            .peer_message_policy
            .lock()
            .expect("peer message policy lock")
            .record_invalid(&pubkey, now_timestamp_as_millis_u64())
    }

    async fn disconnect_peer_for_message_policy(&mut self, pubkey: Pubkey) {
        let Some(session_id) = self
            .public
            .peer_session_map
            .get(&pubkey)
            .map(|peer| peer.session_id)
        else {
            return;
        };
        warn!(
            peer = format!("{pubkey:?}"),
            session = format!("{session_id:?}"),
            "Temporarily banning peer after repeated invalid Fiber messages"
        );
        if let Err(err) = self.public.control.disconnect(session_id).await {
            error!(
                peer = format!("{pubkey:?}"),
                session = format!("{session_id:?}"),
                %err,
                "Failed to disconnect peer banned by Fiber message policy"
            );
        }
    }

    async fn on_init_msg(
        &mut self,
        myself: ActorRef<NetworkActorMessage>,
        peer_pubkey: Pubkey,
        init_msg: Init,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) -> ProcessingChannelResult {
        match self.public.peer_session_map.get(&peer_pubkey) {
            None => {
                return Err(ProcessingChannelError::InvalidParameter(format!(
                    "Peer {:?} is not connected",
                    peer_pubkey
                )));
            }
            Some(info) if info.features.is_some() => {
                warn!("Peer {peer_pubkey:?} sent a duplicate Init message, disconnecting");
                self.fiber
                    .network
                    .send_public_command(PublicNetworkCommand::DisconnectPeer(
                        peer_pubkey,
                        PeerDisconnectReason::DuplicateInitMessage,
                        None,
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                return Ok(());
            }
            Some(_) => {}
        }
        check_chain_hash(&init_msg.chain_hash).map_err(|error| {
            self.fiber
                .network
                .send_public_command(PublicNetworkCommand::DisconnectPeer(
                    peer_pubkey,
                    PeerDisconnectReason::ChainHashMismatch,
                    None,
                ))
                .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            error!(
                "chain hash mismatch with peer {:?}: {:?}, disconnect now...",
                peer_pubkey, error
            );
            ProcessingChannelError::InvalidParameter(error.to_string())
        })?;
        if !init_msg.features.supports_channel_v2()
            || !self.fiber.features.compatible_with(&init_msg.features)
        {
            self.fiber
                .network
                .send_public_command(PublicNetworkCommand::DisconnectPeer(
                    peer_pubkey,
                    PeerDisconnectReason::IncompatibleFeatures,
                    None,
                ))
                .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            return Err(ProcessingChannelError::InvalidParameter(
                "Incompatible peer features: CHANNEL_V2 is required".to_owned(),
            ));
        }
        let info = self
            .public
            .peer_session_map
            .get_mut(&peer_pubkey)
            .expect("peer session checked above");
        self.fiber
            .p2p_peer_features
            .insert(peer_pubkey, init_msg.features.clone());
        if let Some(ip) = extract_ip_from_multiaddr(&info.address) {
            self.fiber.p2p_peer_ips.insert(peer_pubkey, ip);
        }
        info.features = Some(init_msg.features);
        if !info
            .features
            .as_ref()
            .is_some_and(|features| features.supports_jit_channel())
        {
            let removed = self.fiber.jit.remove_persisted_registration(&peer_pubkey);
            if removed
                || self
                    .fiber
                    .store
                    .get_jit_registration(&peer_pubkey)
                    .is_some()
            {
                self.fiber.store.delete_jit_registration(&peer_pubkey);
            }
            for hold in self.fiber.jit.offline_holds_for_peer(&peer_pubkey) {
                if !hold.needs_jit_open || self.fiber.jit.is_offline_hold_waking(&hold.payment_hash)
                {
                    continue;
                }
                let in_progress = self
                    .fiber
                    .store
                    .get_payment_session(hold.payment_hash)
                    .is_some_and(|s| self.fiber.session_has_active_forward(&s));
                if in_progress {
                    continue;
                }
                self.fiber.clear_offline_hold(&hold.payment_hash);
                self.fiber
                    .fail_jit_payment(hold.payment_hash, "peer disabled JIT channels")
                    .await;
            }
            let queued = self.fiber.jit.take_queued(&peer_pubkey);
            let mut queued_changed = !queued.is_empty();
            for payment_hash in queued {
                let in_progress = self
                    .fiber
                    .store
                    .get_payment_session(payment_hash)
                    .is_some_and(|s| {
                        s.status.is_final() || self.fiber.session_has_active_forward(&s)
                    });
                if !in_progress {
                    self.fiber
                        .fail_jit_payment(payment_hash, "peer disabled JIT channels")
                        .await;
                    queued_changed = false;
                }
            }
            if queued_changed {
                self.fiber.persist_jit();
            }
        }
        debug_event!(FiberActorRef::from_network(&myself), "PeerInit");
        self.fiber
            .maybe_send_jit_channel_register(peer_pubkey)
            .await;
        let pending_registers = self.fiber.jit.take_pending_registers(&peer_pubkey);
        let registered = if self.fiber.jit.lsp_pubkey() == Some(peer_pubkey) {
            if self.fiber.peer_advertises_jit(&peer_pubkey) {
                for register in pending_registers {
                    self.fiber.note_jit_lsp_ack(peer_pubkey, &register);
                }
            }
            false
        } else {
            let mut any_registered = false;
            for register in pending_registers {
                let asset = register.funding_udt_type_script.clone();
                if self.fiber.apply_jit_channel_register(peer_pubkey, register) {
                    self.fiber
                        .wake_offline_jit_holds_for_asset(
                            &FiberActorRef::from_network(&myself),
                            peer_pubkey,
                            &asset,
                        )
                        .await;
                    any_registered = true;
                }
            }
            any_registered
        };
        if registered {
            self.fiber
                .resume_waiting_jit_payments(
                    &FiberActorRef::from_network(&myself),
                    peer_pubkey,
                    network_graph,
                )
                .await;
        }
        if let Some(channels) = self.fiber.peer_channel_index.get_channels(&peer_pubkey) {
            let channel_ids = channels.into_iter().collect::<Vec<_>>();
            if !channel_ids.is_empty() {
                let session_id = self
                    .public
                    .peer_session_map
                    .get(&peer_pubkey)
                    .expect("peer session checked above")
                    .session_id;
                myself
                    .send_message(NetworkActorMessage::new_command(
                        PublicNetworkCommand::ReestablishChannels(
                            peer_pubkey,
                            session_id,
                            channel_ids,
                        ),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
            }
        }
        self.fiber
            .replay_authorized_pre_broadcast_tx_signatures(peer_pubkey)
            .await;
        Ok(())
    }
}

pub trait NetworkActorStateStore {
    fn get_network_actor_state(&self, id: &Pubkey) -> Option<PersistentNetworkActorState>;
    fn insert_network_actor_state(&self, id: &Pubkey, state: PersistentNetworkActorState);
}

static CHANNEL_ACTOR_NAME_PREFIX: AtomicU64 = AtomicU64::new(0u64);

// ractor requires that the actor name is unique, so we add a prefix to the actor name.
fn generate_channel_actor_name(local_pubkey: &Pubkey, remote_pubkey: &Pubkey) -> String {
    format!(
        "Channel-{} {:?} <-> {:?}",
        CHANNEL_ACTOR_NAME_PREFIX.fetch_add(1, Ordering::AcqRel),
        local_pubkey,
        remote_pubkey
    )
}

impl<S, C> FiberActorState<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    #[cfg(not(target_arch = "wasm32"))]
    fn hosted_tenant_activity(&self) -> HostedTenantActivity {
        let all_channels = self.store.get_all_channel_states();
        let active_tlcs = all_channels.iter().map(count_active_hosted_tlcs).sum();
        let in_progress_channels = all_channels
            .iter()
            .filter(|channel| is_channel_in_progress_for_hosted_eviction(channel))
            .count();
        let pending_tenant_openings = self
            .pending_tenant_opening_replies
            .values()
            .filter(|replies| replies.iter().any(|reply| !reply.is_closed()))
            .count();
        HostedTenantActivity {
            inflight_payments: self.inflight_payments.len(),
            active_tlcs,
            pending_channel_operations: self.pending_channels.len()
                + self.to_be_accepted_channels.map.len()
                + self.pending_external_funding_replies.len()
                + pending_tenant_openings
                + self.pending_remove_tlcs.len()
                + self.inflight_tracers.len()
                + in_progress_channels,
        }
    }

    fn retry_pending_payments_for_channel(
        &mut self,
        myself: &FiberActorRef,
        channel_outpoint: &OutPoint,
    ) {
        self.wake_existing_channel_waits(myself, channel_outpoint);
        for attempt in self
            .store
            .get_pending_attempts_by_channel_outpoint(channel_outpoint)
        {
            if self.jit.tracks_payment(attempt.payment_hash) {
                continue;
            }
            debug!(
                "Retrying payment attempt {:?} for channel {:?} reestablished",
                attempt.payment_hash, channel_outpoint
            );
            if let Err(err) = myself.send_message(FiberActorMessage::new_event(
                FiberActorEvent::RetrySendPayment(attempt.session_key(), Some(attempt.id)),
            )) {
                debug!(
                    "Failed to register payment retry for {:?}: {:?}",
                    attempt.payment_hash, err
                );
            }
        }
    }

    fn wake_existing_channel_waits(&mut self, myself: &FiberActorRef, channel_outpoint: &OutPoint) {
        let Some(channel_id) = self.outpoint_channel_map.get(channel_outpoint).copied() else {
            return;
        };
        let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
            return;
        };
        let peer = channel.get_remote_pubkey();
        let asset = channel.funding_udt_type_script.clone();
        let now_ms = now_timestamp_as_millis_u64();
        for hold in self.jit.offline_holds_for_peer(&peer) {
            let Some(session) = self.store.get_payment_session(hold.payment_hash) else {
                self.clear_offline_hold(&hold.payment_hash);
                continue;
            };
            if session.status.is_final() {
                self.clear_offline_hold(&hold.payment_hash);
                continue;
            }
            if session.request.udt_type_script != asset {
                continue;
            }
            if !self
                .jit
                .allows_channel_for_payment(channel_id, hold.payment_hash)
                || !self.peer_asset_channel_can_forward(
                    &peer,
                    session.request.amount,
                    hold.payment_hash,
                    &asset,
                )
            {
                continue;
            }
            if now_ms >= hold.deadline_ms {
                let payment_hash = hold.payment_hash;
                let _ = myself.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::JitOfflineHoldTimeout(payment_hash),
                ));
                continue;
            }
            let retrying_attempts: Vec<u64> = session
                .attempts()
                .filter(|attempt| attempt.is_retrying())
                .map(|attempt| attempt.id)
                .collect();
            if self.session_has_active_forward(&session) {
                continue;
            }
            let session_key = PaymentSessionKey::from(hold.payment_hash);
            if self.jit.is_offline_hold_waking(&hold.payment_hash)
                && self.inflight_payments.contains_key(&session_key)
            {
                continue;
            }
            // Phoenix / LSP2 style: keep the persisted offline hold and its deadline intact
            // until forwarding actually proceeds/settles, so a disconnect or restart mid-wake
            // automatically resumes parked with the original deadline.
            self.jit.mark_offline_hold_waking(hold.payment_hash);
            self.jit_retry_delay_ms.remove(&hold.payment_hash);
            self.jit_retry_armed.remove(&hold.payment_hash);
            if retrying_attempts.is_empty() {
                if let Err(err) = myself.send_message(FiberActorMessage::new_event(
                    FiberActorEvent::RetrySendPayment(session_key, None),
                )) {
                    debug!(
                        "Failed to wake offline-held payment {:?} for peer {:?}: {:?}",
                        hold.payment_hash, peer, err
                    );
                }
            } else {
                for attempt_id in retrying_attempts {
                    if let Err(err) = myself.send_message(FiberActorMessage::new_event(
                        FiberActorEvent::RetrySendPayment(session_key, Some(attempt_id)),
                    )) {
                        debug!(
                            "Failed to wake retrying attempt {} of offline-held payment {:?}: {:?}",
                            attempt_id, hold.payment_hash, err
                        );
                    }
                }
            }
        }
        for payment_hash in self.jit.waiting_existing_for_peer(&peer) {
            // The next hop is back. Check it now instead of waiting out a long backoff.
            self.jit_retry_delay_ms.remove(&payment_hash);
            if let Err(err) = myself.send_message(FiberActorMessage::new_event(
                FiberActorEvent::RetrySendPayment(PaymentSessionKey::from(payment_hash), None),
            )) {
                debug!(
                    "Failed to wake JIT payment {:?} for peer {:?}: {:?}",
                    payment_hash, peer, err
                );
            }
        }
    }

    pub fn get_public_key(&self) -> Pubkey {
        self.private_key.pubkey()
    }

    pub fn generate_channel_seed(&mut self) -> [u8; 32] {
        let channel_user_id = self.channels.len();
        let seed = channel_user_id
            .to_be_bytes()
            .into_iter()
            .chain(self.entropy.iter().cloned())
            .collect::<Vec<u8>>();
        let result = blake2b_hash_with_salt(&seed, b"FIBER_CHANNEL_SEED");
        self.entropy = blake2b_hash_with_salt(&result, b"FIBER_NETWORK_ENTROPY_UPDATE");
        result
    }

    fn move_channel_open_record_to_final_id(
        &mut self,
        temporary_channel_id: &Hash256,
        final_channel_id: Hash256,
    ) {
        let record = self
            .store
            .get_channel_open_record(temporary_channel_id)
            .map(|mut record| {
                record.channel_id = final_channel_id;
                record.update_status(ChannelOpeningStatus::FundingTxBuilding);
                record
            });
        let opening = self
            .store
            .get_tenant_channel_opening(temporary_channel_id)
            .map(|mut opening| {
                opening.channel_id = final_channel_id;
                opening
            });
        if record.is_some() || opening.is_some() {
            self.store
                .move_channel_open_records(temporary_channel_id, record, opening);
        }
        // Always migrate in-memory reply waiters even when ChannelActor already
        // atomically moved the persisted opening records during AcceptChannelV2.
        if *temporary_channel_id != final_channel_id {
            if let Some(replies) = self
                .pending_tenant_opening_replies
                .remove(temporary_channel_id)
            {
                self.pending_tenant_opening_replies
                    .entry(final_channel_id)
                    .or_default()
                    .extend(replies);
            }
        }
    }

    /// Reconcile a tenant opening record whose channel state already moved to its final ID
    /// on disk while the opening metadata remained under an earlier (temporary) ID.
    fn reconcile_split_tenant_opening(
        &mut self,
        opening: &mut super::channel::TenantChannelOpening,
    ) {
        if opening.terminated
            || opening.result.is_some()
            || self.channels.contains_key(&opening.channel_id)
            || self
                .store
                .get_channel_actor_state(&opening.channel_id)
                .is_some()
        {
            return;
        }
        let Some(key) = opening
            .command
            .external_channel_signer
            .as_ref()
            .map(|signer| signer.base_public_keys.tlc_base_key)
        else {
            return;
        };
        let old_id = opening.channel_id;
        let old_record = self.store.get_channel_open_record(&old_id);
        if old_record
            .as_ref()
            .is_some_and(|record| record.status == ChannelOpeningStatus::Failed)
        {
            return;
        }
        let mut active_match = None;
        let mut closed_match = None;
        for (_, channel_id, _) in self.store.get_channel_states(None) {
            if channel_id == old_id || self.store.get_channel_open_record(&channel_id).is_some() {
                continue;
            }
            let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
                continue;
            };
            if channel.get_local_channel_public_keys().tlc_base_key == key {
                if !channel.is_closed() {
                    active_match = Some(channel);
                    break;
                }
                if closed_match.is_none() {
                    closed_match = Some(channel);
                }
            }
        }
        let Some(channel) = active_match.or(closed_match) else {
            return;
        };
        let final_id = channel.get_id();
        opening.channel_id = final_id;
        let reconciled_record = old_record.map(|mut record| {
            record.channel_id = final_id;
            if channel.is_closed() {
                if record.status != ChannelOpeningStatus::ChannelReady
                    && record.status != ChannelOpeningStatus::Failed
                {
                    record.fail(format!(
                        "[Channel {}] Channel closed before becoming ready",
                        final_id
                    ));
                }
            } else if channel.state == ChannelState::ChannelReady {
                record.update_status(ChannelOpeningStatus::ChannelReady);
            } else {
                record.update_status(ChannelOpeningStatus::FundingTxBuilding);
            }
            record
        });
        if channel.is_closed() {
            opening.terminated = true;
        } else if let Some(external) = &channel.external_funding {
            if !external.signed_submitted {
                if let Ok(result) =
                    channel.tenant_opening_result(external.unsigned_funding_tx.clone())
                {
                    opening.result = Some(result);
                }
            }
        }
        self.store
            .move_channel_open_records(&old_id, reconciled_record, Some(opening.clone()));
        if old_id != final_id {
            if let Some(replies) = self.pending_tenant_opening_replies.remove(&old_id) {
                self.pending_tenant_opening_replies
                    .entry(final_id)
                    .or_default()
                    .extend(replies);
            }
            if let Some(reply) = self.pending_external_funding_replies.remove(&old_id) {
                self.pending_external_funding_replies
                    .entry(final_id)
                    .or_insert(reply);
            }
        }
    }

    /// Check peer's node announcement and log warnings if funding amount is insufficient for auto-accept
    fn check_and_log_peer_auto_accept_requirements(
        node_info: &super::graph::NodeInfo,
        pubkey: &Pubkey,
        funding_amount: u128,
        funding_udt_type_script: &Option<Script>,
    ) {
        if !tracing::enabled!(tracing::Level::WARN) {
            return;
        }
        if let Some(udt_type_script) = funding_udt_type_script.as_ref() {
            Self::log_sender_udt_funding_warning(
                node_info,
                pubkey,
                funding_amount,
                udt_type_script,
            );
        } else {
            Self::log_sender_ckb_funding_warning(node_info, pubkey, funding_amount);
        }
    }

    /// Log warning when opening channel with UDT funding amount is insufficient for peer's auto-accept
    fn log_sender_udt_funding_warning(
        node_info: &super::graph::NodeInfo,
        pubkey: &Pubkey,
        funding_amount: u128,
        udt_type_script: &Script,
    ) {
        if !tracing::enabled!(tracing::Level::WARN) {
            return;
        }
        if let Some(udt_cfg_info) = node_info.udt_cfg_infos.find_matching_udt(udt_type_script) {
            if let Some(auto_accept_amount) = udt_cfg_info.auto_accept_amount {
                if funding_amount < auto_accept_amount {
                    warn!(
                        "Opening channel to peer {:?} (node: {:?}) with UDT {:?} (name: {:?}) funding amount {} is less than peer's announced auto-accept minimum {}. The channel may not be auto-accepted.",
                        pubkey,
                        node_info.node_name,
                        udt_type_script,
                        udt_cfg_info.name,
                        funding_amount,
                        auto_accept_amount
                    );
                }
            } else {
                warn!(
                    "Opening channel to peer {:?} (node: {:?}) with UDT {:?} (name: {:?}). Peer has this UDT configured but auto-accept is not enabled. The channel may not be auto-accepted.",
                    pubkey, node_info.node_name, udt_type_script, udt_cfg_info.name
                );
            }
        } else {
            warn!(
                "Opening channel to peer {:?} (node: {:?}) with UDT {:?}. UDT type not found in peer's udt_cfg_infos. The channel may not be auto-accepted.",
                pubkey, node_info.node_name, udt_type_script
            );
        }
    }

    /// Log warning when opening channel with CKB funding amount is insufficient for peer's auto-accept
    fn log_sender_ckb_funding_warning(
        node_info: &super::graph::NodeInfo,
        pubkey: &Pubkey,
        funding_amount: u128,
    ) {
        if !tracing::enabled!(tracing::Level::WARN) {
            return;
        }
        if node_info.auto_accept_min_ckb_funding_amount == 0 {
            warn!(
                "Opening channel to peer {:?} (node: {:?}) with CKB funding amount {}. Auto-accept is disabled (auto_accept_min_ckb_funding_amount is 0). The channel may not be auto-accepted.",
                pubkey, node_info.node_name, funding_amount
            );
        } else if funding_amount < node_info.auto_accept_min_ckb_funding_amount as u128 {
            warn!(
                "Opening channel to peer {:?} (node: {:?}) with CKB funding amount {} is less than peer's announced auto-accept minimum {}. The channel may not be auto-accepted.",
                pubkey,
                node_info.node_name,
                funding_amount,
                node_info.auto_accept_min_ckb_funding_amount
            );
        }
    }

    /// Log warning when auto-accept fails for a received OpenChannel request
    fn log_receiver_auto_accept_failure(
        &self,
        pubkey: &Pubkey,
        open_channel: &OpenChannelV2,
        temp_channel_id: Hash256,
    ) {
        if !tracing::enabled!(tracing::Level::WARN) {
            return;
        }
        if self.meets_auto_accept_funding_threshold(open_channel) {
            if let Err(err) = self.validate_inbound_accept_parameters(
                open_channel,
                self.auto_accept_funding_amount(open_channel),
                None,
                None,
                None,
                None,
            ) {
                warn!(
                    "Failed to auto-accept channel {:?} from peer {:?}: {}",
                    temp_channel_id, pubkey, err
                );
                return;
            }
        }
        if let Some(udt_type_script) = open_channel.funding_udt_type_script.as_ref() {
            Self::log_receiver_udt_auto_accept_failure(
                pubkey,
                udt_type_script,
                open_channel.funding_amount,
                temp_channel_id,
            );
        } else {
            Self::log_receiver_ckb_auto_accept_failure(
                pubkey,
                open_channel.funding_amount,
                temp_channel_id,
                self.auto_accept_channel_ckb_funding_amount,
                self.open_channel_auto_accept_min_ckb_funding_amount,
            );
        }
    }

    /// Log warning when auto-accept fails for UDT channel
    fn log_receiver_udt_auto_accept_failure(
        pubkey: &Pubkey,
        udt_type_script: &Script,
        funding_amount: u128,
        temp_channel_id: Hash256,
    ) {
        if !tracing::enabled!(tracing::Level::WARN) {
            return;
        }
        // Find matching UDT in local whitelist
        if let Some(udt_info) = get_udt_info(udt_type_script) {
            if let Some(auto_accept_amount) = udt_info.auto_accept_amount {
                warn!(
                    "Received OpenChannel request from peer {:?} with UDT {:?} (name: {:?}) funding amount {} is less than required auto-accept minimum {}. Channel {:?} will not be auto-accepted and is pending manual acceptance.",
                    pubkey,
                    udt_type_script,
                    udt_info.name,
                    funding_amount,
                    auto_accept_amount,
                    temp_channel_id
                );
            } else {
                warn!(
                    "Received OpenChannel request from peer {:?} with UDT {:?} (name: {:?}). Auto-accept is not enabled for this UDT. Channel {:?} will not be auto-accepted and is pending manual acceptance.",
                    pubkey, udt_type_script, udt_info.name, temp_channel_id
                );
            }
        } else {
            warn!(
                "Received OpenChannel request from peer {:?} with UDT {:?} that is not configured for auto-accept. Channel {:?} will not be auto-accepted and is pending manual acceptance.",
                pubkey, udt_type_script, temp_channel_id
            );
        }
    }

    /// Log warning when auto-accept fails for CKB channel
    fn log_receiver_ckb_auto_accept_failure(
        pubkey: &Pubkey,
        funding_amount: u128,
        temp_channel_id: Hash256,
        auto_accept_channel_ckb_funding_amount: u64,
        open_channel_auto_accept_min_ckb_funding_amount: u64,
    ) {
        if !tracing::enabled!(tracing::Level::WARN) {
            return;
        }
        if auto_accept_channel_ckb_funding_amount == 0 {
            warn!(
                "Received OpenChannel request from peer {:?} with CKB funding amount {}. Auto-accept is disabled (auto_accept_channel_ckb_funding_amount is 0). Channel {:?} will not be auto-accepted and is pending manual acceptance.",
                pubkey, funding_amount, temp_channel_id
            );
        } else {
            warn!(
                "Received OpenChannel request from peer {:?} with CKB funding amount {} is less than required auto-accept minimum {}. Channel {:?} will not be auto-accepted and is pending manual acceptance.",
                pubkey,
                funding_amount,
                open_channel_auto_accept_min_ckb_funding_amount,
                temp_channel_id
            );
        }
    }

    async fn create_outbound_channel(
        &mut self,
        open_channel: OpenChannelCommand,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) -> Result<(ActorRef<ChannelActorMessage>, Hash256), ProcessingChannelError> {
        self.create_outbound_channel_with_sponsor(open_channel, network_graph, None, None, false)
            .await
    }

    async fn create_outbound_channel_with_sponsor(
        &mut self,
        open_channel: OpenChannelCommand,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
        sponsor_remote_reserve_max_ckb: Option<u64>,
        funding_timeout_override: Option<u64>,
        pre_broadcast_jit: bool,
    ) -> Result<(ActorRef<ChannelActorMessage>, Hash256), ProcessingChannelError> {
        // Enforce the signing boundary here as internal actor calls bypass the RPC allowlist.
        if self.network.public_network.is_none() {
            return Err(ProcessingChannelError::InvalidParameter(
                "hosted tenant outbound channels require user-owned external signer material"
                    .into(),
            ));
        }
        let store = self.store.clone();
        let network = self.network.clone();
        let OpenChannelCommand {
            pubkey,
            funding_amount,
            public,
            one_way,
            shutdown_script,
            funding_udt_type_script,
            commitment_fee_rate,
            commitment_delay_epoch,
            funding_fee_rate,
            tlc_expiry_delta,
            tlc_min_value,
            tlc_fee_proportional_millionths,
            max_tlc_value_in_flight,
            max_tlc_number_in_flight,
        } = open_channel;
        let remote_pubkey = pubkey;
        self.check_feature_compatibility(&remote_pubkey)?;

        if public && one_way {
            return Err(ProcessingChannelError::InvalidParameter(
                "An one-way channel cannot be public".to_string(),
            ));
        }

        // Check peer's node announcement for auto-accept requirements
        let graph = network_graph.read().await;
        if let Some(node_info) = graph.get_node(&remote_pubkey) {
            Self::check_and_log_peer_auto_accept_requirements(
                node_info,
                &remote_pubkey,
                funding_amount,
                &funding_udt_type_script,
            );
        }
        drop(graph);

        if let Some(udt_type_script) = funding_udt_type_script.as_ref() {
            if !check_udt_script(udt_type_script) {
                return Err(ProcessingChannelError::InvalidParameter(
                    "Invalid UDT type script".to_string(),
                ));
            }
        }

        if tlc_expiry_delta.is_some_and(|d| d < MIN_TLC_EXPIRY_DELTA) {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "TLC expiry delta is too small, expect larger than {}, got {}",
                MIN_TLC_EXPIRY_DELTA,
                tlc_expiry_delta.unwrap()
            )));
        }

        let tlc_expiry_delta = tlc_expiry_delta.unwrap_or(self.tlc_expiry_delta);
        let commitment_delay_epochs = commitment_delay_epoch.map_or_else(
            || EpochNumberWithFraction::new(DEFAULT_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value(),
            |epochs| epochs.full_value(),
        );
        check_tlc_delta_with_epochs(tlc_expiry_delta, commitment_delay_epochs)?;

        let shutdown_script =
            shutdown_script.unwrap_or_else(|| self.default_shutdown_script.clone());

        let channel_signer = ChannelSigner::local(InMemorySigner::generate_from_seed(
            &self.generate_channel_seed(),
        ));
        let (tx, rx) = oneshot::channel::<Hash256>();
        let channel = Actor::spawn_linked(
            Some(generate_channel_actor_name(
                &self.get_public_key(),
                &remote_pubkey,
            )),
            ChannelActor::new(
                self.get_public_key(),
                remote_pubkey,
                network.clone(),
                store,
                self.store_actor.clone(),
            )
            .with_signing_events(self.signing_events.clone()),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::OpenChannel(OpenChannelParameter {
                    funding_amount,
                    channel_signer,
                    tlc_info: ChannelTlcInfo::new(
                        tlc_min_value.unwrap_or(self.tlc_min_value),
                        tlc_expiry_delta,
                        tlc_fee_proportional_millionths
                            .unwrap_or(self.tlc_fee_proportional_millionths),
                        now_timestamp_as_millis_u64(),
                    ),
                    public_channel_info: public.then_some(PublicChannelInfo::new()),
                    is_one_way: one_way,
                    funding_udt_type_script,
                    shutdown_script,
                    channel_id_sender: tx,
                    commitment_fee_rate,
                    commitment_delay_epoch,
                    funding_fee_rate,
                    max_tlc_value_in_flight: max_tlc_value_in_flight
                        .unwrap_or(DEFAULT_MAX_TLC_VALUE_IN_FLIGHT),
                    max_tlc_number_in_flight: max_tlc_number_in_flight
                        .unwrap_or(MAX_TLC_NUMBER_IN_FLIGHT),
                }),
                ephemeral_config: ChannelEphemeralConfig {
                    funding_timeout_seconds: funding_timeout_override
                        .unwrap_or(self.channel_ephemeral_config.funding_timeout_seconds),
                    sponsor_remote_reserve_max_ckb,
                    pre_broadcast_jit,
                    require_zero_remote_funding: funding_timeout_override.is_some()
                        || pre_broadcast_jit
                        || sponsor_remote_reserve_max_ckb.is_some(),
                    jit_setup_phase_timeouts: funding_timeout_override.is_some()
                        || pre_broadcast_jit
                        || sponsor_remote_reserve_max_ckb.is_some(),
                    ..self.channel_ephemeral_config.clone()
                },
                private_key: self.private_key.clone(),
            },
            network.clone().get_cell(),
        )
        .await
        .map_err(|e| ProcessingChannelError::SpawnErr(e.to_string()))?
        .0;
        let temp_channel_id = rx.await.expect("msg received");
        // Record the channel opening attempt before emitting ChannelCreated so listeners
        // reacting to ChannelCreated observe the persisted open record immediately.
        let record = ChannelOpenRecord::new(temp_channel_id, remote_pubkey, funding_amount);
        self.store.insert_channel_open_record(record);
        self.on_channel_created(temp_channel_id, remote_pubkey, channel.clone());

        Ok((channel, temp_channel_id))
    }

    /// Create an outbound channel with external funding.
    /// Similar to create_outbound_channel, but the user will sign the funding transaction
    /// with their own wallet.
    async fn create_outbound_channel_with_external_funding(
        &mut self,
        command: OpenChannelWithExternalFundingCommand,
    ) -> Result<(ActorRef<ChannelActorMessage>, Hash256), ProcessingChannelError> {
        if self.network.public_network.is_none() && command.external_channel_signer.is_none() {
            return Err(ProcessingChannelError::InvalidParameter(
                "hosted tenant outbound channels require user-owned external signer material"
                    .into(),
            ));
        }
        if let Ok(Some(local_funding_lock)) = call_t!(
            self.chain_actor,
            CkbChainMessage::GetFundingSourceLockScript,
            DEFAULT_CHAIN_ACTOR_TIMEOUT
        ) {
            if command.funding_lock_script == local_funding_lock {
                return Err(ProcessingChannelError::InvalidParameter(
                    "External funding lock script cannot match the node's local funding source lock script"
                        .to_string(),
                ));
            }
        }
        let store = self.store.clone();
        let network = self.network.clone();
        let OpenChannelWithExternalFundingCommand {
            pubkey,
            funding_amount,
            public,
            shutdown_script,
            funding_lock_script,
            funding_lock_script_cell_deps,
            funding_udt_type_script,
            commitment_fee_rate,
            commitment_delay_epoch,
            funding_fee_rate,
            tlc_expiry_delta,
            tlc_min_value,
            tlc_fee_proportional_millionths,
            max_tlc_value_in_flight,
            max_tlc_number_in_flight,
            external_channel_signer,
        } = command;

        let remote_pubkey = self.is_peer_available(&pubkey).then_some(pubkey).ok_or(
            ProcessingChannelError::InvalidParameter(format!(
                "Peer {:?} is not connected",
                &pubkey
            )),
        )?;

        self.check_feature_compatibility(&remote_pubkey)?;

        if let Some(udt_type_script) = funding_udt_type_script.as_ref() {
            if !check_udt_script(udt_type_script) {
                return Err(ProcessingChannelError::InvalidParameter(
                    "Invalid UDT type script".to_string(),
                ));
            }
        }

        if tlc_expiry_delta.is_some_and(|d| d < MIN_TLC_EXPIRY_DELTA) {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "TLC expiry delta is too small, expect larger than {}, got {}",
                MIN_TLC_EXPIRY_DELTA,
                tlc_expiry_delta.unwrap()
            )));
        }

        let tlc_expiry_delta = tlc_expiry_delta.unwrap_or(self.tlc_expiry_delta);
        let commitment_delay_epochs = commitment_delay_epoch.map_or_else(
            || EpochNumberWithFraction::new(DEFAULT_COMMITMENT_DELAY_EPOCHS, 0, 1).full_value(),
            |epochs| epochs.full_value(),
        );
        check_tlc_delta_with_epochs(tlc_expiry_delta, commitment_delay_epochs)?;

        if let Some(signer) = external_channel_signer.as_ref() {
            let temp_id =
                derive_temp_channel_id_from_tlc_key(&signer.base_public_keys.tlc_base_key);
            if self.channels.contains_key(&temp_id) {
                return Err(ProcessingChannelError::InvalidParameter(format!(
                    "external signer channel opening {temp_id} is already in progress"
                )));
            }
        }

        let channel_signer = if external_channel_signer.is_some() {
            ChannelSigner::external()
        } else {
            ChannelSigner::local(InMemorySigner::generate_from_seed(
                &self.generate_channel_seed(),
            ))
        };
        let (tx, rx) = oneshot::channel::<Hash256>();
        let channel = Actor::spawn_linked(
            Some(generate_channel_actor_name(
                &self.get_public_key(),
                &remote_pubkey,
            )),
            ChannelActor::new(
                self.get_public_key(),
                remote_pubkey,
                network.clone(),
                store,
                self.store_actor.clone(),
            )
            .with_signing_events(self.signing_events.clone()),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::OpenChannelWithExternalFunding(
                    OpenChannelWithExternalFundingParameter {
                        funding_amount,
                        channel_signer,
                        tlc_info: ChannelTlcInfo::new(
                            tlc_min_value.unwrap_or(self.tlc_min_value),
                            tlc_expiry_delta,
                            tlc_fee_proportional_millionths
                                .unwrap_or(self.tlc_fee_proportional_millionths),
                            now_timestamp_as_millis_u64(),
                        ),
                        public_channel_info: public.then_some(PublicChannelInfo::new()),
                        funding_udt_type_script,
                        shutdown_script,
                        funding_lock_script,
                        funding_lock_script_cell_deps,
                        channel_id_sender: tx,
                        commitment_fee_rate,
                        commitment_delay_epoch,
                        funding_fee_rate,
                        max_tlc_value_in_flight: max_tlc_value_in_flight
                            .unwrap_or(DEFAULT_MAX_TLC_VALUE_IN_FLIGHT),
                        max_tlc_number_in_flight: max_tlc_number_in_flight
                            .unwrap_or(MAX_TLC_NUMBER_IN_FLIGHT),
                        external_channel_signer,
                    },
                ),
                ephemeral_config: self.channel_ephemeral_config.clone(),
                private_key: self.private_key.clone(),
            },
            network.clone().get_cell(),
        )
        .await
        .map_err(|e| ProcessingChannelError::SpawnErr(e.to_string()))?
        .0;
        let temp_channel_id = rx.await.expect("msg received");
        // Record the external-funding opening attempt under the temporary id before emitting
        // ChannelCreated so listeners reacting to ChannelCreated observe the open record.
        // It will be re-keyed once the peer accepts and the final channel id is known.
        let record = ChannelOpenRecord::new(temp_channel_id, remote_pubkey, funding_amount);
        self.store.insert_channel_open_record(record);
        self.on_channel_created(temp_channel_id, remote_pubkey, channel.clone());

        Ok((channel, temp_channel_id))
    }

    pub async fn create_inbound_channel(
        &mut self,
        accept_channel: AcceptChannelCommand,
    ) -> Result<(ActorRef<ChannelActorMessage>, Hash256, Hash256), ProcessingChannelError> {
        self.create_inbound_channel_with_jit_carve_out(accept_channel, false, 0)
            .await
    }

    async fn create_inbound_channel_with_jit_carve_out(
        &mut self,
        accept_channel: AcceptChannelCommand,
        accept_jit_reserve_carve_out: bool,
        jit_open_fee_credit: u64,
    ) -> Result<(ActorRef<ChannelActorMessage>, Hash256, Hash256), ProcessingChannelError> {
        if self.network.public_network.is_none() {
            return Err(ProcessingChannelError::InvalidParameter(
                "hosted tenants do not accept inbound channels".into(),
            ));
        }
        self.prune_expired_to_be_accepted_channels();
        let store = self.store.clone();
        let AcceptChannelCommand {
            temp_channel_id,
            funding_amount,
            shutdown_script,
            max_tlc_number_in_flight,
            max_tlc_value_in_flight,
            min_tlc_value,
            tlc_fee_proportional_millionths,
            tlc_expiry_delta,
        } = accept_channel;

        let (remote_pubkey, pending_open) = self
            .to_be_accepted_channels
            .map
            .get(&temp_channel_id)
            .cloned()
            .ok_or_else(|| {
                ProcessingChannelError::InvalidParameter(format!(
                    "No channel with temp id {:?} found",
                    temp_channel_id
                ))
            })?;
        let ValidatedInboundAcceptParameters {
            funding_amount,
            reserved_ckb_amount,
            shutdown_script,
            tlc_expiry_delta: selected_tlc_expiry_delta,
            tlc_fee_proportional_millionths: selected_tlc_fee_proportional_millionths,
            max_tlc_number_in_flight: selected_max_tlc_number_in_flight,
        } = self.validate_inbound_accept_parameters(
            &pending_open.open_channel,
            funding_amount,
            shutdown_script,
            max_tlc_number_in_flight,
            tlc_fee_proportional_millionths,
            tlc_expiry_delta,
        )?;

        let network = self.network.clone();
        let id = pending_open.open_channel.channel_id;
        if let Some(channel) = self.channels.get(&id) {
            warn!("A channel of id {:?} is already created, returning it", &id);
            self.to_be_accepted_channels.remove(&temp_channel_id);
            return Ok((channel.clone(), temp_channel_id, id));
        }

        let channel_signer = ChannelSigner::local(InMemorySigner::generate_from_seed(
            &self.generate_channel_seed(),
        ));
        let (tx, rx) = oneshot::channel::<Hash256>();
        let channel = Actor::spawn_linked(
            Some(generate_channel_actor_name(
                &self.get_public_key(),
                &remote_pubkey,
            )),
            ChannelActor::new(
                self.get_public_key(),
                remote_pubkey,
                network.clone(),
                store,
                self.store_actor.clone(),
            )
            .with_signing_events(self.signing_events.clone()),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::AcceptChannel(AcceptChannelParameter {
                    funding_amount,
                    reserved_ckb_amount,
                    tlc_info: ChannelTlcInfo::new(
                        min_tlc_value.unwrap_or(self.tlc_min_value),
                        selected_tlc_expiry_delta,
                        selected_tlc_fee_proportional_millionths,
                        now_timestamp_as_millis_u64(),
                    ),
                    public_channel_info: pending_open
                        .open_channel
                        .is_public()
                        .then_some(PublicChannelInfo::new()),
                    channel_signer,
                    open_channel: pending_open.open_channel,
                    shutdown_script,
                    channel_id_sender: Some(tx),
                    max_tlc_number_in_flight: selected_max_tlc_number_in_flight,
                    max_tlc_value_in_flight: max_tlc_value_in_flight.unwrap_or(u128::MAX),
                }),
                ephemeral_config: ChannelEphemeralConfig {
                    accept_jit_reserve_carve_out,
                    jit_open_fee_credit,
                    ..self.channel_ephemeral_config.clone()
                },
                private_key: self.private_key.clone(),
            },
            network.clone().get_cell(),
        )
        .await
        .map_err(|e| ProcessingChannelError::SpawnErr(e.to_string()))?
        .0;
        self.to_be_accepted_channels.remove(&temp_channel_id);
        let new_id = rx.await.expect("msg received");
        self.on_channel_created(new_id, remote_pubkey, channel.clone());

        self.move_channel_open_record_to_final_id(&temp_channel_id, new_id);

        Ok((channel, temp_channel_id, new_id))
    }

    fn is_channel_online(&self, channel_id: &Hash256) -> bool {
        self.peer_channel_index
            .get_peer_by_channel_id(channel_id)
            .is_some_and(|peer| self.is_peer_available(&peer))
    }

    fn is_peer_available(&self, pubkey: &Pubkey) -> bool {
        self.p2p_peers.contains_key(pubkey) || self.in_process_peers.contains_key(pubkey)
    }

    fn auto_accept_funding_amount(&self, open_channel: &OpenChannelV2) -> u128 {
        if open_channel.funding_udt_type_script.is_some() {
            0
        } else {
            self.auto_accept_channel_ckb_funding_amount as u128
        }
    }

    fn meets_auto_accept_funding_threshold(&self, open_channel: &OpenChannelV2) -> bool {
        if let Some(udt_type_script) = open_channel.funding_udt_type_script.as_ref() {
            is_udt_type_auto_accept(udt_type_script, open_channel.funding_amount)
        } else {
            self.auto_accept_channel_ckb_funding_amount > 0
                && open_channel.funding_amount
                    >= self.open_channel_auto_accept_min_ckb_funding_amount as u128
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn validate_inbound_accept_parameters(
        &self,
        open_channel: &OpenChannelV2,
        funding_amount: u128,
        shutdown_script: Option<Script>,
        max_tlc_number_in_flight: Option<u64>,
        tlc_fee_proportional_millionths: Option<u128>,
        tlc_expiry_delta: Option<u64>,
    ) -> Result<ValidatedInboundAcceptParameters, ProcessingChannelError> {
        let selected_tlc_expiry_delta = tlc_expiry_delta.unwrap_or(self.tlc_expiry_delta);
        check_tlc_delta_with_epochs(
            selected_tlc_expiry_delta,
            open_channel.commitment_delay_epoch,
        )?;

        let selected_tlc_fee_proportional_millionths =
            tlc_fee_proportional_millionths.unwrap_or(self.tlc_fee_proportional_millionths);
        check_tlc_fee_proportional_millionths(selected_tlc_fee_proportional_millionths)?;

        let shutdown_script =
            shutdown_script.unwrap_or_else(|| self.default_shutdown_script.clone());
        let (funding_amount, reserved_ckb_amount) = get_funding_and_reserved_amount(
            funding_amount,
            &shutdown_script,
            &open_channel.funding_udt_type_script,
        )?;

        let public = open_channel.is_public();
        let is_one_way = open_channel.is_one_way();
        if public && is_one_way {
            return Err(ProcessingChannelError::InvalidParameter(
                "An one-way channel cannot be public".to_string(),
            ));
        }
        if public && open_channel.channel_announcement_nonce.is_none() {
            return Err(ProcessingChannelError::InvalidParameter(
                "Public channel should have channel announcement nonce and public channel info"
                    .to_string(),
            ));
        }
        if !public && open_channel.channel_announcement_nonce.is_some() {
            return Err(ProcessingChannelError::InvalidParameter(
                "Non-public channel should not have channel announcement nonce and public channel info"
                    .to_string(),
            ));
        }
        check_public_channel_udt_type_script_size(public, &open_channel.funding_udt_type_script)?;

        let selected_max_tlc_number_in_flight =
            max_tlc_number_in_flight.unwrap_or(MAX_TLC_NUMBER_IN_FLIGHT);
        ChannelActorState::check_accept_channel_parameters_for_values(
            funding_amount,
            open_channel.funding_amount,
            reserved_ckb_amount,
            open_channel.reserved_ckb_amount,
            open_channel.commitment_fee_rate,
            &open_channel.funding_udt_type_script,
            &shutdown_script,
            &open_channel.shutdown_script,
            selected_max_tlc_number_in_flight,
            open_channel.max_tlc_number_in_flight,
        )?;

        if !is_tlc_key_derivation_safe(
            &open_channel.tlc_basepoint,
            &open_channel.first_per_commitment_point,
        ) || !is_tlc_key_derivation_safe(
            &open_channel.tlc_basepoint,
            &open_channel.second_per_commitment_point,
        ) {
            return Err(ProcessingChannelError::InvalidParameter(
                "peer tlc_basepoint and per_commitment_point derive to invalid key".to_string(),
            ));
        }

        Ok(ValidatedInboundAcceptParameters {
            funding_amount,
            reserved_ckb_amount,
            shutdown_script,
            tlc_expiry_delta: selected_tlc_expiry_delta,
            tlc_fee_proportional_millionths: selected_tlc_fee_proportional_millionths,
            max_tlc_number_in_flight: selected_max_tlc_number_in_flight,
        })
    }

    fn will_auto_accept_open_channel(&self, open_channel: &OpenChannelV2) -> bool {
        self.meets_auto_accept_funding_threshold(open_channel)
            && self
                .validate_inbound_accept_parameters(
                    open_channel,
                    self.auto_accept_funding_amount(open_channel),
                    None,
                    None,
                    None,
                    None,
                )
                .is_ok()
    }

    fn unaccepted_channel_global_limit(&self) -> usize {
        if self.pending_channels_number_limit == 0 {
            0
        } else {
            (self.pending_channels_number_limit / 2).max(1)
        }
    }

    fn check_peer_pending_channel_limit(&self, peer_pubkey: Pubkey) -> ProcessingChannelResult {
        let peer_limit = self.to_be_accepted_channels.total_number_limit;
        let peer_count = self
            .peer_channel_index
            .opening_channel_count_by_peer(&peer_pubkey)
            + self
                .to_be_accepted_channels
                .pending_accept_count(&peer_pubkey);

        if peer_count.saturating_add(1) > peer_limit {
            return Err(ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(
                format!("Peer pending channel count exceeds the limit {peer_limit}"),
            ));
        }
        Ok(())
    }

    fn check_pending_channel_limit(
        &self,
        peer_pubkey: Pubkey,
        auto_accept: bool,
        evicted_unaccepted: usize,
    ) -> ProcessingChannelResult {
        let global_limit = self.pending_channels_number_limit;
        let projected_unaccepted = self
            .to_be_accepted_channels
            .map
            .len()
            .saturating_sub(evicted_unaccepted);
        let total_count = self.peer_channel_index.opening_channel_count() + projected_unaccepted;

        if total_count.saturating_add(1) > global_limit {
            return Err(ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(
                format!("Global pending channel count exceeds the limit {global_limit}"),
            ));
        }

        if !auto_accept {
            let unaccepted_limit = self.unaccepted_channel_global_limit();
            if projected_unaccepted.saturating_add(1) > unaccepted_limit {
                return Err(ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(
                    format!(
                        "Global unaccepted channel offer count exceeds the limit {unaccepted_limit}"
                    ),
                ));
            }
        }

        self.check_peer_pending_channel_limit(peer_pubkey)
    }

    fn check_feature_compatibility(&self, pubkey: &Pubkey) -> ProcessingChannelResult {
        let peer_features = self
            .in_process_peers
            .get(pubkey)
            .map(|peer| &peer.features)
            .or_else(|| self.p2p_peer_features.get(pubkey));
        if let Some(peer_features) = peer_features {
            // check peer features
            if !peer_features.supports_channel_v2() || !self.features.compatible_with(peer_features)
            {
                return Err(ProcessingChannelError::InvalidParameter(format!(
                    "Peer {:?} features {:?} are not compatible with our features {:?}",
                    pubkey, peer_features, self.features
                )));
            }
        } else {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "Peer {:?}'s feature not found, waiting for peer to send Init message",
                pubkey
            )));
        }
        Ok(())
    }

    fn only_abort_funding_on_input_spent(&self, channel_id: &Hash256) -> bool {
        self.store
            .get_channel_actor_state(channel_id)
            .is_some_and(|channel_state| {
                (channel_state.has_submitted_local_external_funding()
                    && channel_state.funding_tx_confirmed_at.is_none()
                    && !channel_state.is_ready()
                    && !channel_state.is_closed())
                    || (matches!(
                        channel_state.state,
                        ChannelState::ChannelReady | ChannelState::ShuttingDown(_)
                    ) && channel_state.funding_tx_confirmed_at.is_none()
                        && (self
                            .store
                            .get_jit_reserve_credit(channel_id)
                            .is_some_and(|c| c.awaiting_funding_confirmation)
                            || self
                                .store
                                .get_pre_broadcast_jit(channel_id)
                                .is_some_and(|p| p.broadcast_authorized)))
            })
    }

    pub async fn trace_tx(
        &mut self,
        tx_hash: Hash256,
        tx_kind: InFlightCkbTxKind,
        watched_inputs: Vec<OutPoint>,
        only_abort_on_input_spent: bool,
    ) -> crate::Result<()> {
        if let Some(existing) = self.inflight_tracers.get(&tx_hash) {
            if !watched_inputs.is_empty() || only_abort_on_input_spent {
                existing.send_message(InFlightCkbTxActorMessage::WatchInputs {
                    inputs: watched_inputs,
                    only_abort_on_input_spent,
                })?;
            } else {
                debug!("Skipping duplicate tracer for tx {:?}", tx_hash);
            }
            return Ok(());
        }
        let handler = InFlightCkbTxActor {
            chain_actor: self.chain_actor.clone(),
            chain_client: self.chain_client.clone(),
            network_actor: self.network.clone(),
            tx_hash,
            tx_kind,
            confirmations: CKB_TX_TRACING_CONFIRMATIONS,
        };

        let (actor_ref, _) = Actor::spawn_linked(
            None,
            handler,
            InFlightCkbTxActorArguments {
                transaction: None,
                watched_inputs,
                only_abort_on_input_spent,
            },
            self.network.get_cell(),
        )
        .await?;
        self.inflight_tracers.insert(tx_hash, actor_ref);

        Ok(())
    }

    pub async fn send_tx(
        &mut self,
        tx: TransactionView,
        tx_kind: InFlightCkbTxKind,
    ) -> crate::Result<()> {
        let tx_hash: Hash256 = tx.hash().into();
        let only_abort_on_input_spent = match &tx_kind {
            InFlightCkbTxKind::Funding(channel_id) => {
                self.only_abort_funding_on_input_spent(channel_id)
            }
            InFlightCkbTxKind::Closing(..) => false,
        };
        if let Some(existing) = self.inflight_tracers.get(&tx_hash) {
            // A trace-only actor already exists for this tx_hash.
            // Upgrade it with the actual transaction for broadcasting.
            debug!(
                "Upgrading existing tracer for tx {:?} with transaction payload",
                tx_hash
            );
            existing.send_message(InFlightCkbTxActorMessage::SendTx {
                tx,
                only_abort_on_input_spent,
            })?;
            return Ok(());
        }
        debug!(
            "Spawning InFlightCkbTxActor: tx_hash={:?}, tx_kind={:?}, confirmations={}, inputs={}, outputs={}",
            tx_hash,
            tx_kind,
            CKB_TX_TRACING_CONFIRMATIONS,
            tx.inputs().len(),
            tx.outputs().len(),
        );

        let handler = InFlightCkbTxActor {
            chain_actor: self.chain_actor.clone(),
            chain_client: self.chain_client.clone(),
            network_actor: self.network.clone(),
            tx_hash,
            tx_kind,
            confirmations: CKB_TX_TRACING_CONFIRMATIONS,
        };

        let watched_inputs = if matches!(handler.tx_kind, InFlightCkbTxKind::Funding(_)) {
            tx.input_pts_iter().collect()
        } else {
            Vec::new()
        };

        let (actor_ref, _) = Actor::spawn_linked(
            None,
            handler,
            InFlightCkbTxActorArguments {
                transaction: Some(tx),
                watched_inputs,
                only_abort_on_input_spent,
            },
            self.network.get_cell(),
        )
        .await?;
        self.inflight_tracers.insert(tx_hash, actor_ref);

        Ok(())
    }

    pub async fn on_funding_transaction_failed(&mut self, outpoint: OutPoint, input_spent: bool) {
        if !input_spent {
            if let Some(&channel_id) = self.pending_channels.get(&outpoint) {
                if self.only_abort_funding_on_input_spent(&channel_id) {
                    warn!(
                        "Keeping pending external-funding channel {} after non-double-spend funding tx failure {:?}: signed funding tx may still confirm",
                        channel_id, outpoint
                    );
                    let watched_inputs = self
                        .store
                        .get_channel_actor_state(&channel_id)
                        .and_then(|channel_state| {
                            channel_state.funding_tx.as_ref().map(|tx| {
                                tx.raw()
                                    .inputs()
                                    .into_iter()
                                    .map(|input| input.previous_output())
                                    .collect()
                            })
                        })
                        .unwrap_or_default();
                    if let Err(err) = self
                        .trace_tx(
                            outpoint.tx_hash().into(),
                            InFlightCkbTxKind::Funding(channel_id),
                            watched_inputs,
                            true,
                        )
                        .await
                    {
                        error!(
                            "Failed to re-arm external funding transaction tracer for channel {}: {}",
                            channel_id, err
                        );
                    }
                    return;
                }
            }
        }

        let Some(channel_id) = self.pending_channels.remove(&outpoint) else {
            warn!(
                "Funding transaction failed for outpoint {:?} but no channel found",
                &outpoint
            );
            return;
        };

        let stop_reason = if input_spent {
            StopReason::FundingInputSpent
        } else {
            StopReason::FundingFailed
        };

        self.send_message_to_channel_actor(
            channel_id,
            None,
            ChannelActorMessage::Event(ChannelEvent::Stop(stop_reason)),
        )
        .await;
    }

    pub async fn abort_funding(&mut self, channel_id_or_outpoint: Either<Hash256, OutPoint>) {
        self.abort_funding_with_detail(channel_id_or_outpoint, None)
            .await;
    }

    pub async fn abort_funding_with_detail(
        &mut self,
        channel_id_or_outpoint: Either<Hash256, OutPoint>,
        detail: Option<String>,
    ) {
        debug!("abort_funding called with {:?}", channel_id_or_outpoint);
        let channel_id = match channel_id_or_outpoint {
            Either::Left(channel_id) => channel_id,
            Either::Right(outpoint) => match self.pending_channels.remove(&outpoint) {
                Some(channel_id) => channel_id,
                None => {
                    warn!(
                        "Funding transaction failed for outpoint {:?} but no channel found",
                        &outpoint
                    );
                    return;
                }
            },
        };

        let stop_reason = match detail {
            Some(d) => StopReason::FundingFailedWithDetail(d),
            None => StopReason::FundingFailed,
        };

        self.send_message_to_channel_actor(
            channel_id,
            None,
            ChannelActorMessage::Event(ChannelEvent::Stop(stop_reason)),
        )
        .await;
    }

    pub async fn abandon_channel(&mut self, channel_id: Hash256) -> ProcessingChannelResult {
        if let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) {
            if channel_actor_state.has_submitted_local_external_funding() {
                return Err(ProcessingChannelError::InvalidParameter(format!(
                    "Channel {} has released a signed external funding transaction and cannot be abandoned",
                    channel_id
                )));
            }
            match channel_actor_state.state {
                ChannelState::ChannelReady
                | ChannelState::ShuttingDown(_)
                | ChannelState::Closed(_)
                | ChannelState::Stale => {
                    return Err(ProcessingChannelError::InvalidParameter(format!(
                        "Channel {} is in state {:?}, cannot be abandoned, please shutdown the channel instead",
                        channel_id, channel_actor_state.state
                    )));
                }
                ChannelState::AwaitingChannelReady(_)
                    if !self
                        .store
                        .get_pre_broadcast_jit(&channel_id)
                        .is_some_and(|r| !r.broadcast_authorized && !r.broadcast_started) =>
                {
                    return Err(ProcessingChannelError::InvalidParameter(format!(
                        "Channel {} is in state {:?}, cannot be abandoned, please shutdown the channel instead",
                        channel_id, channel_actor_state.state
                    )));
                }
                ChannelState::AwaitingTxSignatures(flags)
                    if flags.contains(AwaitingTxSignaturesFlags::OUR_TX_SIGNATURES_SENT) =>
                {
                    return Err(ProcessingChannelError::InvalidParameter(format!(
                        "Channel {} is in state {:?} and our signature has been sent. It cannot be abandoned. please wait for chain commitment.",
                        channel_id, channel_actor_state.state
                    )));
                }
                _ => {
                    if channel_actor_state.funding_tx_confirmed_at.is_some()
                        || self
                            .store
                            .get_pre_broadcast_jit(&channel_id)
                            .is_some_and(|r| r.broadcast_authorized || r.broadcast_started)
                    {
                        return Err(ProcessingChannelError::InvalidParameter(format!(
                            "Channel {} funding transaction is already broadcast or confirmed, please shutdown the channel instead",
                            channel_id,
                        )));
                    }
                }
            }
        }

        if let Some(channel) = self.channels.get(&channel_id) {
            if channel
                .send_message(ChannelActorMessage::Event(ChannelEvent::Stop(
                    StopReason::Abandon,
                )))
                .is_err()
            {
                return Err(ProcessingChannelError::InternalError(format!(
                    "Failed to stop channel actor {}",
                    channel_id
                )));
            }
        } else {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "Channel {} not found",
                channel_id
            )));
        }
        return Ok(());
    }

    fn schedule_peer_reconnect_backoff(&self, peer_id: PeerId, attempt: u32) {
        let delay = compute_peer_reconnect_delay(attempt);
        debug_event!(self.network, "PeerReconnectBackoffScheduled");
        self.network.send_public_after(delay, move || {
            PublicNetworkCommand::PeerReconnectBackoffTick(peer_id, attempt)
        });
    }

    async fn send_fiber_message(
        &self,
        pubkey: &Pubkey,
        message: FiberMessage,
    ) -> crate::Result<()> {
        if let Some(peer) = self.in_process_peers.get(pubkey) {
            peer.actor
                .send_message(FiberActorMessage::new_event(FiberActorEvent::PeerMessage(
                    self.get_public_key(),
                    message,
                )))
                .map_err(|error| Error::InternalError(anyhow::anyhow!(error.to_string())))?;
            return Ok(());
        }
        if let Some(peer) = self.p2p_peers.get(pubkey) {
            peer.control
                .send_message_to(
                    peer.session_id,
                    FIBER_PROTOCOL_ID,
                    message.to_molecule_bytes(),
                )
                .await?;
            return Ok(());
        }
        Err(Error::PeerNotFound(*pubkey))
    }

    fn queue_retryable_remove_tlc(
        &mut self,
        channel_id: Hash256,
        remove_tlc: &RemoveTlcCommand,
    ) -> bool {
        let Some(mut state) = self.store.get_channel_actor_state(&channel_id) else {
            return false;
        };
        if !matches!(
            state.state,
            ChannelState::ChannelReady | ChannelState::ShuttingDown(_)
        ) {
            return false;
        }

        if let RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage }) =
            &remove_tlc.reason
        {
            if let Some(tlc) = state.tlc_state.get(&TLCId::Received(remove_tlc.id)) {
                let payment_hash = tlc.payment_hash;
                self.store.insert_preimage(payment_hash, *payment_preimage);
                self.network
                    .send_message(FiberActorMessage::new_notification(
                        NetworkServiceEvent::PreimageCreated(payment_hash, *payment_preimage),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
            }
        }

        let operation = RetryableTlcOperation::RemoveTlc(
            TLCId::Received(remove_tlc.id),
            remove_tlc.reason.clone(),
        );
        if !state.retryable_tlc_operations.contains(&operation) {
            state.retryable_tlc_operations.push_back(operation);
        }
        let signing_update = self.signing_events.prepare(&state);
        self.store.insert_channel_actor_state(state);
        signing_update.publish();
        true
    }

    async fn send_command_to_channel(
        &mut self,
        channel_id: Hash256,
        command: ChannelCommand,
    ) -> crate::Result<()> {
        match command {
            // Need to handle the force shutdown command specially because the ChannelActor
            // may not exist when remote peer is disconnected.
            ChannelCommand::Shutdown(shutdown, rpc_reply) if shutdown.force => {
                if let Some(actor) = self.channels.get(&channel_id) {
                    actor.send_message(ChannelActorMessage::Command(ChannelCommand::Shutdown(
                        shutdown, rpc_reply,
                    )))?;
                    Ok(())
                } else {
                    match self.store.get_channel_actor_state(&channel_id) {
                        Some(mut state) => {
                            match state.state {
                                ChannelState::ChannelReady => {
                                    debug!("Handling force shutdown command in ChannelReady state");
                                }
                                ChannelState::ShuttingDown(flags) => {
                                    debug!(
                                        "Handling force shutdown command in ShuttingDown state, flags: {:?}",
                                        &flags
                                    );
                                }
                                ChannelState::AwaitingChannelReady(flags)
                                    if flags
                                        .contains(AwaitingChannelReadyFlags::OUR_CHANNEL_READY)
                                        && state.latest_commitment_transaction().is_some() =>
                                {
                                    debug!(
                                        "Handling force shutdown command in AwaitingChannelReady state, flags: {:?}",
                                        &flags
                                    );
                                }
                                ChannelState::AwaitingTxSignatures(_)
                                    if state.ephemeral_config.external_funding.signed_submitted
                                        && state.funding_tx_confirmed_at.is_some()
                                        && state.latest_commitment_transaction().is_some() =>
                                {
                                    debug!("Handling force shutdown after early external funding confirmation");
                                }
                                _ => {
                                    let error = Error::ChannelError(
                                        ProcessingChannelError::InvalidState(format!(
                                            "Handling force shutdown command invalid state {:?}",
                                            &state.state
                                        )),
                                    );

                                    let _ = rpc_reply.send(Err(error.to_string()));
                                    return Err(error);
                                }
                            };

                            let transaction = match state.get_latest_commitment_transaction().await
                            {
                                Ok(tx) => tx,
                                Err(e) => {
                                    let error = Error::ChannelError(e);
                                    let _ = rpc_reply.send(Err(error.to_string()));
                                    return Err(error);
                                }
                            };

                            self.network
                                .send_message(FiberActorMessage::new_event(
                                    FiberActorEvent::ClosingTransactionPending(
                                        state.get_id(),
                                        state.get_remote_pubkey(),
                                        transaction,
                                        true,
                                    ),
                                ))
                                .expect(ASSUME_NETWORK_ACTOR_ALIVE);

                            state.align_force_close_commitment_numbers();
                            if let Some(close) = state.session.closing.as_mut() {
                                close.superseded_by_force_close = true;
                            }
                            state.update_state(ChannelState::ShuttingDown(
                                ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION,
                            ));
                            let signing_update = self.signing_events.prepare(&state);
                            self.store.insert_channel_actor_state(state);
                            signing_update.publish();
                            if let Some(ref store_actor) = self.store_actor {
                                store_actor
                                    .cast(StoreActorMessage::RequestBackup)
                                    .map_err(|e| Error::DBInternalError(e.to_string()))?;
                            }

                            let _ = rpc_reply.send(Ok(()));
                            Ok(())
                        }
                        None => {
                            let error = Error::ChannelNotFound(channel_id);
                            let _ = rpc_reply.send(Err(error.to_string()));
                            Err(error)
                        }
                    }
                }
            }
            _ => match self.channels.get(&channel_id) {
                Some(actor) => {
                    actor.send_message(ChannelActorMessage::Command(command))?;
                    Ok(())
                }
                None => {
                    // if it's relay remove tlc, insert it into ChannelActorState's retryable queue
                    if let ChannelCommand::RemoveTlc(remove_tlc, _) = &command {
                        self.queue_retryable_remove_tlc(channel_id, remove_tlc);
                    }

                    let error = Error::ChannelNotFound(channel_id);
                    if let Some(rpc_reply) = command.rpc_reply_port() {
                        let _ = rpc_reply.send(Err(error.to_string()));
                    }
                    Err(error)
                }
            },
        }
    }

    async fn reestablish_channel(
        &mut self,
        channel_id: Hash256,
    ) -> Result<ActorRef<ChannelActorMessage>, Error> {
        if let Some(actor) = self.channels.get(&channel_id).cloned() {
            debug!(
                "Channel {:x} already exists, reusing live actor for reestablishment",
                &channel_id
            );
            if let Err(err) =
                actor.send_message(ChannelActorMessage::Event(ChannelEvent::PeerReconnected))
            {
                error!("Failed to send PeerReconnected error: {err:?}");
            }
            Ok(actor)
        } else {
            Err(Error::ChannelNotFound(channel_id))
        }
    }

    async fn restore_offline_channel(
        &mut self,
        remote_pubkey: Pubkey,
        channel_id: Hash256,
    ) -> Result<ActorRef<ChannelActorMessage>, Error> {
        if let Some(actor) = self.channels.get(&channel_id).cloned() {
            return Ok(actor);
        }

        let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) else {
            return Err(Error::ChannelNotFound(channel_id));
        };
        let Some(restore_mode) = channel_actor_state.offline_restore_mode() else {
            return Err(Error::ChannelError(ProcessingChannelError::InvalidState(
                format!(
                    "Channel {:x} cannot be restored offline from state {:?}",
                    &channel_id, channel_actor_state.state
                ),
            )));
        };

        debug!("Restoring persisted channel actor {:x}", &channel_id);
        let is_jit_open = self
            .store
            .get_jit_tracking()
            .is_some_and(|saved| saved.opens.iter().any(|open| open.channel_id == channel_id));
        let mut ephemeral_config = self.channel_ephemeral_config.clone();
        let mut restored_sponsor_cap = None;
        if is_jit_open {
            ephemeral_config.funding_timeout_seconds = ephemeral_config
                .funding_timeout_seconds
                .min(DEFAULT_JIT_FUNDING_TIMEOUT_SECONDS);
            ephemeral_config.jit_setup_phase_timeouts = true;
            if !channel_actor_state.is_acceptor && channel_actor_state.to_remote_amount == 0 {
                ephemeral_config.require_zero_remote_funding = true;
            }
            if !channel_actor_state.is_acceptor
                && self.jit.config().sponsor_receiver_reserve
                && channel_actor_state.funding_tx.is_none()
                && channel_actor_state.to_remote_amount == 0
            {
                let has_prior_channel = self
                    .store
                    .get_channel_ids_by_pubkey(&remote_pubkey)
                    .into_iter()
                    .any(|id| id != channel_id);
                if let Ok(local_reserved_cap) = reserved_capacity(
                    &channel_actor_state.local_shutdown_script,
                    &channel_actor_state.funding_udt_type_script,
                ) {
                    let local_reserved = local_reserved_cap.as_u64();
                    let remaining_budget = match channel_actor_state
                        .funding_udt_type_script
                        .as_ref()
                    {
                        Some(script) => self
                            .jit
                            .config()
                            .udt_policy(script)
                            .map_or(0, |policy| policy.ckb_capacity)
                            .saturating_sub(local_reserved),
                        None => {
                            let used_ckb =
                                channel_actor_state
                                    .to_local_amount
                                    .saturating_add(u128::from(
                                        channel_actor_state.local_reserved_ckb_amount,
                                    ));
                            u64::try_from(self.jit.config().max_funding.saturating_sub(used_ckb))
                                .unwrap_or(u64::MAX)
                        }
                    };
                    let cap = remaining_budget.min(local_reserved);
                    if let Some(saved_cap) = self.jit.sponsored_channel_cap(&channel_id) {
                        ephemeral_config.sponsor_remote_reserve_max_ckb = Some(saved_cap.min(cap));
                    } else if self.jit.peer_eligible_for_sponsor(
                        &remote_pubkey,
                        cap,
                        has_prior_channel,
                    ) {
                        ephemeral_config.sponsor_remote_reserve_max_ckb = Some(cap);
                        restored_sponsor_cap = Some(cap);
                    }
                }
            }
        }
        let (channel, _) = Actor::spawn_linked(
            Some(generate_channel_actor_name(
                &self.get_public_key(),
                &remote_pubkey,
            )),
            ChannelActor::new(
                self.get_public_key(),
                remote_pubkey,
                self.network.clone(),
                self.store.clone(),
                self.store_actor.clone(),
            )
            .with_signing_events(self.signing_events.clone()),
            ChannelInitializationParameter {
                operation: ChannelInitializationOperation::RestoreOfflineChannel(channel_id),
                ephemeral_config,
                private_key: self.private_key.clone(),
            },
            self.network.get_cell(),
        )
        .await?;
        if let Some(cap) = restored_sponsor_cap {
            self.jit
                .reserve_sponsored_open(remote_pubkey, channel_id, cap);
        }

        if channel_actor_state
            .offline_restore_mode()
            .is_some_and(|mode| mode == OfflineChannelRestoreMode::ReestablishPeer)
        {
            self.register_channel_actor(channel_id, remote_pubkey, channel.clone());
        } else {
            debug_assert_eq!(restore_mode, OfflineChannelRestoreMode::WatchChain);
            self.channels.insert(channel_id, channel.clone());
        }
        if let Some(outpoint) = channel_actor_state.get_funding_transaction_outpoint() {
            self.outpoint_channel_map
                .insert(outpoint.clone(), channel_id);
            if matches!(
                channel_actor_state.state,
                ChannelState::ChannelReady | ChannelState::ShuttingDown(_)
            ) && channel_actor_state.funding_tx_confirmed_at.is_none()
                && self
                    .store
                    .get_jit_reserve_credit(&channel_id)
                    .is_some_and(|credit| {
                        credit.awaiting_funding_confirmation && credit.reserve_credit_remaining == 0
                    })
            {
                let complete_funding_tx = match channel_actor_state.funding_tx.clone() {
                    Some(tx) if self.is_funding_tx_witnesses_complete(&tx).await => Some(tx),
                    _ => None,
                };
                if let Some(funding_tx) = complete_funding_tx {
                    self.on_funding_transaction_pending(channel_id, funding_tx, outpoint)
                        .await;
                } else {
                    self.watch_pre_broadcast_jit_funding(channel_id, outpoint)
                        .await;
                }
            }
        }
        if is_pending_channel_state(&channel_actor_state.state) {
            self.peer_channel_index.mark_channel_opening(channel_id);
        }
        debug!("channel {:x} restored offline successfully", &channel_id);

        Ok(channel)
    }

    fn restore_persisted_jit_sponsorship(&mut self) {
        let Some(saved) = self.store.get_jit_tracking() else {
            return;
        };
        let mut restored_total = saved.sponsored_total_ckb;
        let mut live_opens = Vec::new();
        for entry in saved.sponsored_opens {
            match self.store.get_channel_actor_state(&entry.channel_id) {
                None => {
                    restored_total = restored_total.saturating_sub(entry.reserve_ckb);
                }
                Some(channel)
                    if matches!(channel.state, ChannelState::Closed(flags) if flags.intersects(CloseFlags::FUNDING_ABORTED | CloseFlags::ABANDONED))
                        && channel.funding_tx_confirmed_at.is_none() =>
                {
                    restored_total = restored_total.saturating_sub(entry.reserve_ckb);
                }
                Some(channel)
                    if matches!(
                        channel.state,
                        ChannelState::ChannelReady
                            | ChannelState::ShuttingDown(_)
                            | ChannelState::Closed(_)
                    ) => {}
                Some(_) => {
                    live_opens.push((entry.channel_id, entry.peer, entry.reserve_ckb));
                }
            }
        }
        self.jit.restore_sponsored_state(restored_total, live_opens);
    }

    async fn restore_persisted_offline_channels(&mut self) -> HashSet<PaymentSessionKey> {
        self.restore_persisted_jit_sponsorship();
        for mut opening in self.store.list_tenant_channel_openings() {
            self.reconcile_split_tenant_opening(&mut opening);
            if !opening.terminated
                && opening.result.is_none()
                && !self.channels.contains_key(&opening.channel_id)
                && self
                    .store
                    .get_channel_actor_state(&opening.channel_id)
                    .is_none()
            {
                let open_record = self.store.get_channel_open_record(&opening.channel_id);
                let is_final_record = open_record.as_ref().is_some_and(|record| {
                    matches!(
                        record.status,
                        ChannelOpeningStatus::ChannelReady | ChannelOpeningStatus::Failed
                    )
                });
                if !is_final_record {
                    if let Some(mut record) = open_record {
                        record.fail(format!(
                            "[Channel {}] Tenant channel opening interrupted before funding",
                            opening.channel_id
                        ));
                        self.store.insert_channel_open_record(record);
                    }
                    self.pending_external_funding_replies
                        .remove(&opening.channel_id);
                    self.store
                        .delete_tenant_channel_opening(&opening.channel_id);
                }
            }
        }
        let mut payment_hashes = self.store.reconcile_attempts_channel_index();
        for (pubkey, channel_id, _channel_state) in self.store.get_channel_states(None) {
            let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) else {
                continue;
            };
            if channel_actor_state.state == ChannelState::Closed(CloseFlags::FUNDING_ABORTED) {
                // The channel can persist its terminal state before the network actor
                // deletes it. Replay the normal cleanup if a crash interrupted that step.
                self.network
                    .send_message(FiberActorMessage::new_event(
                        FiberActorEvent::ChannelActorStopped(channel_id, StopReason::AbortFunding),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                continue;
            }
            if channel_actor_state.state == ChannelState::Closed(CloseFlags::ABANDONED) {
                // Replay abandonment cleanup if a crash interrupted between persisting
                // `Closed(ABANDONED)` and updating the opening record / deleting actor state (#8).
                self.network
                    .send_message(FiberActorMessage::new_event(
                        FiberActorEvent::ChannelActorStopped(channel_id, StopReason::Abandon),
                    ))
                    .expect(ASSUME_NETWORK_ACTOR_ALIVE);
                continue;
            }
            // Recover final outcomes from live upstream TLCs, not completed payment history.
            if !channel_actor_state.is_closed() {
                for tlc in channel_actor_state
                    .tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .filter(|tlc| tlc.removed_reason.is_none())
                {
                    let scoped = PaymentSessionKey {
                        payment_hash: tlc.payment_hash,
                        upstream_tlc_key: Some(UpstreamTlcKey {
                            incoming_channel_id: channel_id,
                            incoming_tlc_id: u64::from(tlc.tlc_id),
                        }),
                    };
                    for key in [tlc.payment_hash.into(), scoped] {
                        let Some(session) = self.store.get_payment_session(key) else {
                            continue;
                        };
                        if session.status.is_final()
                            && session
                                .request
                                .trampoline_context
                                .as_ref()
                                .is_some_and(|context| {
                                    context.previous_tlcs.iter().any(|previous| {
                                        previous.prev_channel_id == channel_id
                                            && previous.prev_tlc_id == u64::from(tlc.tlc_id)
                                            && trampoline_upstream_tlc_needs_settlement(
                                                &channel_actor_state,
                                                tlc.payment_hash,
                                                previous,
                                            )
                                    })
                                })
                        {
                            self.pending_trampoline_settlements
                                .entry(channel_id)
                                .or_default()
                                .insert(key);
                        }
                    }
                }
            }
            // Reuse the channel state already loaded for restoration. Attempt
            // indexes can be cleared before a channel outcome is fully applied,
            // or before a trampoline result has reached its upstream TLC.
            payment_hashes.extend(channel_actor_state.tlc_state.all_tlcs().filter_map(|tlc| {
                let pending = if tlc.is_offered() {
                    tlc.attempt_id.is_some() && !tlc.applied_flags.contains(AppliedFlags::REMOVE)
                } else {
                    tlc.removed_reason.is_none()
                };
                pending.then_some(tlc.session_key())
            }));
            payment_hashes.extend(
                channel_actor_state
                    .retryable_tlc_operations
                    .iter()
                    .filter_map(|operation| match operation {
                        RetryableTlcOperation::AddTlc(command) if command.attempt_id.is_some() => {
                            Some(command.session_key())
                        }
                        _ => None,
                    }),
            );
            {
                let session = &channel_actor_state.session;
                payment_hashes.extend(
                    session
                        .remove_effects
                        .iter()
                        .filter_map(|(tlc, _)| tlc.attempt_id.map(|_| tlc.session_key())),
                );
            }
            if matches!(channel_actor_state.state, ChannelState::Closed(_)) {
                // A receipt can retire the source before a persisted payment retry's timer runs.
                if let Some(outpoint) = channel_actor_state.get_funding_transaction_outpoint() {
                    let attempts = self
                        .store
                        .get_pending_attempts_by_channel_outpoint(&outpoint);
                    if !attempts.is_empty() {
                        if let Err(error) = fiber_types::channel_v2_validation::validate_channel_v2(
                            &channel_actor_state.core,
                        ) {
                            warn!(
                                ?channel_id,
                                ?error,
                                "Not resuming payments from invalid closed signing history"
                            );
                            continue;
                        }
                    }
                    for attempt in attempts {
                        // Recovery keys follow the current first hop; recheck durable ownership.
                        let owned = attempt.first_hop_channel_outpoint_eq(&outpoint)
                            && (channel_actor_state.owns_payment_attempt(&attempt) || {
                                let session = &channel_actor_state.session;
                                session.remove_effects.iter().any(|(tlc, _)| {
                                    tlc.session_key() == attempt.session_key()
                                        && tlc.attempt_id == Some(attempt.id)
                                })
                            });
                        if !owned {
                            let _ = self.network.send_message(FiberActorMessage::new_event(
                                FiberActorEvent::ResumePaymentAfterClosedChannel(
                                    attempt.session_key(),
                                    attempt.id,
                                ),
                            ));
                        }
                    }
                }
            }
            if !channel_actor_state.is_closed()
                && self
                    .store
                    .get_channel_open_record(&channel_id)
                    .is_some_and(|r| r.status == ChannelOpeningStatus::Failed)
            {
                // Finish a recorded funding abort that crashed between writing
                // `ChannelOpeningStatus::Failed` and persisting `Closed(FUNDING_ABORTED)`.
                if self
                    .store
                    .get_tenant_channel_opening(&channel_id)
                    .is_some_and(|opening| !opening.terminated)
                {
                    self.store.delete_tenant_channel_opening(&channel_id);
                }
                self.on_channel_actor_stopped(channel_id, StopReason::AbortFunding)
                    .await;
                continue;
            }
            if channel_actor_state.offline_restore_mode().is_none() {
                continue;
            }

            if let Err(err) = self.restore_offline_channel(pubkey, channel_id).await {
                error!(
                    "Failed to restore persisted channel actor {:x}: {:?}",
                    channel_id, err
                );
            } else if is_waiting_local_force_close_confirmation(&channel_actor_state) {
                match channel_actor_state
                    .get_latest_commitment_transaction()
                    .await
                {
                    Ok(tx) => {
                        if let Err(err) = self
                            .trace_tx(
                                tx.hash().into(),
                                InFlightCkbTxKind::Closing(pubkey, channel_id, true),
                                Vec::new(),
                                false,
                            )
                            .await
                        {
                            warn!(
                                "Failed to trace local force-close commitment tx for channel {:x} on restore: {:?}",
                                channel_id, err
                            );
                        }
                    }
                    Err(err) => {
                        warn!(
                            "Failed to rebuild local force-close commitment tx for channel {:x} on restore: {:?}",
                            channel_id, err
                        );
                    }
                }
            }
        }
        // Reconcile durable opening records on startup:
        // - Re-emit idempotent `ChannelFundingAborted` for failed openings whose actor state was
        //   already deleted so watchtower cleanup survives crashes between delete and notify (#7).
        // - Expire durable inbound offers left in `WaitingForPeer` past deadline across restart (#10).
        let now_ms = now_timestamp_as_millis_u64();
        let offer_ttl_ms = self.to_be_accepted_channels.ttl_ms;
        for record in self.store.get_channel_open_records() {
            let needs_abort_replay = record.status == ChannelOpeningStatus::Failed;
            let needs_offer_expiry =
                record.is_acceptor && record.status == ChannelOpeningStatus::WaitingForPeer;
            if !needs_abort_replay && !needs_offer_expiry {
                continue;
            }
            if self
                .store
                .get_channel_actor_state(&record.channel_id)
                .is_some()
            {
                continue;
            }
            if needs_abort_replay {
                self.network
                    .send_message(FiberActorMessage::new_notification(
                        NetworkServiceEvent::ChannelFundingAborted(record.channel_id),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            } else if needs_offer_expiry {
                if now_ms.saturating_sub(record.created_at) >= offer_ttl_ms {
                    self.store.delete_channel_open_record(&record.channel_id);
                    self.network
                        .send_message(FiberActorMessage::new_notification(
                            NetworkServiceEvent::PendingChannelOfferExpired(record.channel_id),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                } else {
                    self.orphaned_inbound_offers
                        .insert(record.channel_id, record.created_at);
                }
            }
        }
        payment_hashes
    }

    fn disconnect_in_process_peer(&mut self, pubkey: Pubkey) {
        if self.in_process_peers.remove(&pubkey).is_none() {
            return;
        }
        if self.p2p_peers.contains_key(&pubkey) {
            return;
        }
        if let Some(channel_ids) = self.peer_channel_index.get_channels(&pubkey) {
            for channel_id in channel_ids {
                if let Some(channel) = self.channels.get(&channel_id) {
                    if let Err(error) = channel
                        .send_message(ChannelActorMessage::Event(ChannelEvent::PeerDisconnected))
                    {
                        error!(
                            "Failed to disconnect in-process channel actor {:x}: {:?}",
                            channel_id, error
                        );
                    }
                }
            }
        }
    }

    fn prune_expired_to_be_accepted_channels(&mut self) {
        let now_ms = now_timestamp_as_millis_u64();
        let expired = self.to_be_accepted_channels.prune_expired(now_ms);
        for channel_id in expired {
            self.store.delete_channel_open_record(&channel_id);
            self.network
                .send_message(FiberActorMessage::new_notification(
                    NetworkServiceEvent::PendingChannelOfferExpired(channel_id),
                ))
                .expect(ASSUME_NETWORK_MYSELF_ALIVE);
        }
        // Also prune durable inbound offers orphaned across restart (#10) in O(pending).
        let offer_ttl_ms = self.to_be_accepted_channels.ttl_ms;
        let orphaned_expired: Vec<Hash256> = self
            .orphaned_inbound_offers
            .iter()
            .filter_map(|(&channel_id, &created_at)| {
                (now_ms.saturating_sub(created_at) >= offer_ttl_ms).then_some(channel_id)
            })
            .collect();
        for channel_id in orphaned_expired {
            self.orphaned_inbound_offers.remove(&channel_id);
            let Some(record) = self.store.get_channel_open_record(&channel_id) else {
                continue;
            };
            if record.is_acceptor
                && record.status == ChannelOpeningStatus::WaitingForPeer
                && !self.to_be_accepted_channels.map.contains_key(&channel_id)
                && self.store.get_channel_actor_state(&channel_id).is_none()
            {
                self.store.delete_channel_open_record(&channel_id);
                self.network
                    .send_message(FiberActorMessage::new_notification(
                        NetworkServiceEvent::PendingChannelOfferExpired(channel_id),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }
        }
    }

    fn persist_live_channels_offline_for_shutdown(&self) {
        for channel_id in self.channels.keys().copied().collect::<Vec<_>>() {
            let Some(mut channel_state) = self.store.get_channel_actor_state(&channel_id) else {
                continue;
            };

            if channel_state.is_closed() {
                continue;
            }

            channel_state.mark_reestablishing_offline();
            let signing_update = self.signing_events.prepare(&channel_state);
            self.store.insert_channel_actor_state(channel_state);
            signing_update.publish();
        }
    }

    fn register_channel_actor(
        &mut self,
        id: Hash256,
        pubkey: Pubkey,
        actor: ActorRef<ChannelActorMessage>,
    ) {
        self.channels.insert(id, actor.clone());
        self.peer_channel_index.add_channel(pubkey, id);
    }

    fn on_channel_created(
        &mut self,
        id: Hash256,
        pubkey: Pubkey,
        actor: ActorRef<ChannelActorMessage>,
    ) {
        self.register_channel_actor(id, pubkey, actor);
        self.peer_channel_index.mark_channel_opening(id);
        debug!("Channel {:x} created", &id);
        // Notify outside observers.
        self.network
            .send_message(FiberActorMessage::new_notification(
                NetworkServiceEvent::ChannelCreated(pubkey, id),
            ))
            .expect(ASSUME_NETWORK_MYSELF_ALIVE);
    }

    async fn on_closing_transaction_pending(
        &mut self,
        channel_id: Hash256,
        pubkey: Pubkey,
        transaction: TransactionView,
        force: bool,
    ) {
        let tx_hash: Byte32 = transaction.hash();
        let force_flag = if force { "forcefully" } else { "cooperatively" };
        info!(
            "Channel ({:?}) to peer {:?} is closed {:?}. Broadcasting closing transaction ({:?}) now.",
            &channel_id, &pubkey, &tx_hash, force_flag
        );
        if let Err(err) = self
            .send_tx(
                transaction,
                InFlightCkbTxKind::Closing(pubkey, channel_id, force),
            )
            .await
        {
            error!("failed to send closing tx: {}", err);
        }
    }

    async fn on_closing_transaction_confirmed(
        &mut self,
        pubkey: &Pubkey,
        channel_id: &Hash256,
        tx_hash: Byte32,
        force: bool,
        close_by_us: bool,
    ) {
        let already_durably_closed = !force
            && !self.store.has_watch_channel(channel_id)
            && self
                .store
                .get_channel_actor_state(channel_id)
                .is_some_and(|st| matches!(st.state, ChannelState::Closed(_)));
        match self.channels.get(channel_id) {
            Some(channel_actor) => {
                let _ = channel_actor.send_message(ChannelActorMessage::Event(
                    ChannelEvent::ClosingTransactionConfirmed(tx_hash.unpack(), force, close_by_us),
                ));
            }
            None => {
                debug!("Channel {channel_id} actor is exit, try to update channel state");
                // channel is already exit, we should not try to reestablish channel since we
                // received a close transaction, so we just update channel actor state
                if let Some(mut state) = self.store.get_channel_actor_state(channel_id) {
                    // setup required field:
                    state.network = Some(self.network.clone());
                    state.private_key = Some(self.private_key.clone());
                    match state
                        .update_close_transaction_confirmed(tx_hash.unpack(), force, close_by_us)
                        .await
                    {
                        Ok(_) => {
                            let should_restore_onchain_settlement_actor =
                                state.can_restore_offline_actor();
                            let signing_update = self.signing_events.prepare(&state);
                            self.store.insert_channel_actor_state(state);
                            signing_update.publish();
                            if should_restore_onchain_settlement_actor {
                                if let Err(err) =
                                    self.restore_offline_channel(*pubkey, *channel_id).await
                                {
                                    error!(
                                        "failed to restore on-chain settlement actor for {:?}: {:?}",
                                        channel_id, err
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            error!("failed to update_close_transaction_confirmed {err:?}");
                        }
                    }
                }
            }
        }

        self.peer_channel_index.remove_channel(pubkey, channel_id);
        if !force {
            // Bound deduplication set by retiring entries whose channels are durably closed
            // and no longer have an active actor (#15).
            if self.published_channel_closed.len() >= 256 {
                let store = &self.store;
                let channels = &self.channels;
                self.published_channel_closed.retain(|(cid, _)| {
                    channels.contains_key(cid)
                        || store
                            .get_channel_actor_state(cid)
                            .is_some_and(|st| !matches!(st.state, ChannelState::Closed(_)))
                });
            }
            if !already_durably_closed
                && self
                    .published_channel_closed
                    .insert((*channel_id, tx_hash.clone()))
            {
                // Notify outside observers at most once per (channel_id, tx_hash).
                self.network
                    .send_message(FiberActorMessage::new_notification(
                        NetworkServiceEvent::ChannelClosed(*pubkey, *channel_id, tx_hash.clone()),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }
        }
    }

    fn reply_tenant_opening(
        &mut self,
        channel_id: Hash256,
        result: Result<fiber_json_types::OpenChannelWithExternalFundingResult, String>,
    ) {
        if let Some(replies) = self.pending_tenant_opening_replies.remove(&channel_id) {
            for reply in replies {
                let _ = reply.send(result.clone());
            }
        }
    }

    async fn on_channel_actor_stopped(&mut self, channel_id: Hash256, reason: StopReason) {
        self.reply_tenant_opening(
            channel_id,
            Err(format!("tenant channel opening stopped: {reason:?}")),
        );
        // all check passed, now begin to remove from memory and DB
        if let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) {
            self.peer_channel_index
                .remove_channel(&channel_actor_state.remote_pubkey, &channel_id);
        }
        self.channels.remove(&channel_id);
        self.channels_funding_lock_script_cache.remove(&channel_id);
        if let Some(reply) = self.pending_external_funding_replies.remove(&channel_id) {
            let err = format!(
                "Channel {:?} stopped before unsigned external funding tx was returned: {:?}",
                channel_id, reason
            );
            warn!("{}", err);
            let _ = reply.send(Err(err));
        }

        let channel_closed = self
            .store
            .get_channel_actor_state(&channel_id)
            .is_none_or(|ch| matches!(ch.state, ChannelState::Closed(_)));
        if reason == StopReason::Abandon || reason.is_abort_funding() {
            if let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) {
                // remove from transaction track actor
                if let Some(funding_tx) = channel_actor_state.funding_tx.as_ref() {
                    self.chain_actor
                        .send_message(CkbChainMessage::RemoveFundingTx(
                            funding_tx.calc_tx_hash().into(),
                        ))
                        .expect(ASSUME_CHAIN_ACTOR_ALWAYS_ALIVE_FOR_NOW);
                }
                let signing_update = self.signing_events.prepare_removed(channel_id);
                self.store.delete_channel_actor_state(&channel_id);
                signing_update.publish();
            }
            // notify event observers, such as remove from watchtower
            self.network
                .send_message(FiberActorMessage::new_notification(
                    if reason == StopReason::Abandon {
                        NetworkServiceEvent::ChannelAbandon(channel_id)
                    } else {
                        NetworkServiceEvent::ChannelFundingAborted(channel_id)
                    },
                ))
                .expect(ASSUME_NETWORK_MYSELF_ALIVE);
        }
        if reason == StopReason::Abandon || reason.is_abort_funding() || channel_closed {
            self.store.delete_pre_broadcast_jit(&channel_id);
        }
        self.jit.remove_pre_broadcast(&channel_id);
        self.jit.remove_carve_out(&channel_id);

        self.to_be_accepted_channels.remove(&channel_id);
        self.orphaned_inbound_offers.remove(&channel_id);
        if let Some((outpoint, _)) = self
            .outpoint_channel_map
            .iter()
            .find(|(_, id)| *id == &channel_id)
        {
            self.pending_channels.remove(outpoint);
            self.last_channel_ready_scan.remove(outpoint);
            self.pending_channel_ready_retry_scans.remove(outpoint);
        }
        self.outpoint_channel_map.retain(|_, id| *id != channel_id);
    }

    pub async fn on_open_channel_msg(
        &mut self,
        peer_pubkey: Pubkey,
        open_channel: OpenChannelV2,
    ) -> ProcessingChannelResult {
        if self.network.public_network.is_none() {
            return Err(ProcessingChannelError::InvalidParameter(
                "hosted tenants do not accept inbound channels".into(),
            ));
        }
        let id = open_channel.channel_id;
        let remote_funding_amount = open_channel.funding_amount;

        if open_channel.chain_hash != get_chain_hash() {
            return Err(ProcessingChannelError::InvalidParameter(format!(
                "Invalid chain hash {:?}, expected {:?}",
                open_channel.chain_hash,
                get_chain_hash()
            )));
        }

        if self.channels.contains_key(&id) || self.store.get_channel_actor_state(&id).is_some() {
            return Err(ProcessingChannelError::RepeatedProcessing(format!(
                "Channel {:?} already exists",
                id
            )));
        }

        self.prune_expired_to_be_accepted_channels();
        let result = self
            .check_feature_compatibility(&peer_pubkey)
            .and_then(|_| {
                check_public_channel_udt_type_script_size(
                    open_channel.is_public(),
                    &open_channel.funding_udt_type_script,
                )?;
                check_open_channel_parameters(
                    &open_channel.funding_udt_type_script,
                    &open_channel.shutdown_script,
                    open_channel.reserved_ckb_amount,
                    open_channel.funding_fee_rate,
                    open_channel.commitment_fee_rate,
                    open_channel.commitment_delay_epoch,
                    open_channel.max_tlc_number_in_flight,
                )
            })
            .and_then(|_| {
                let mut evicted_candidate = None;
                if !self.to_be_accepted_channels.map.contains_key(&id) {
                    let auto_accept = self.will_auto_accept_open_channel(&open_channel);
                    if !auto_accept {
                        self.check_peer_pending_channel_limit(peer_pubkey)?;
                        let unaccepted_limit = self.unaccepted_channel_global_limit();
                        evicted_candidate = self
                            .to_be_accepted_channels
                            .select_eviction_candidate(&peer_pubkey, unaccepted_limit);
                    }
                    self.check_pending_channel_limit(
                        peer_pubkey,
                        auto_accept,
                        usize::from(evicted_candidate.is_some()),
                    )?;
                }
                self.to_be_accepted_channels
                    .check_can_insert(&id, &peer_pubkey, &open_channel)?;
                if let Some(evicted_id) = evicted_candidate {
                    self.to_be_accepted_channels.remove(&evicted_id);
                    self.store.delete_channel_open_record(&evicted_id);
                    self.orphaned_inbound_offers.remove(&evicted_id);
                    let _ = self
                        .network
                        .send_message(FiberActorMessage::new_notification(
                            NetworkServiceEvent::PendingChannelOfferExpired(evicted_id),
                        ));
                }
                self.to_be_accepted_channels
                    .try_insert(id, peer_pubkey, open_channel)
            });

        match result {
            Ok(_) => {
                // Create a persistent record so the accepting side can see this pending channel
                // via list_channels(only_pending=true) and across node restarts.
                let record = ChannelOpenRecord::new_inbound(id, peer_pubkey, remote_funding_amount);
                self.store.insert_channel_open_record(record);

                // Notify outside observers.
                self.network
                    .send_message(FiberActorMessage::new_notification(
                        NetworkServiceEvent::ChannelPendingToBeAccepted(peer_pubkey, id),
                    ))
                    .expect(ASSUME_NETWORK_MYSELF_ALIVE);
            }
            Err(ProcessingChannelError::RepeatedProcessing(_)) => {
                // ignore duplicated open channel request
            }
            Err(ref err) => {
                debug_event!(self.network, "ChannelPendingToBeRejected");
                // A rejected OpenChannel would otherwise leave the initiator waiting in
                // NegotiatingFunding until its funding timeout. Resource-limit rejections may
                // be retried, but an invalid request is fatal for the initiator.
                if matches!(
                    &err,
                    ProcessingChannelError::InvalidParameter(_)
                        | ProcessingChannelError::CapacityError(_)
                ) {
                    let abort = FiberMessageWithTarget {
                        target: peer_pubkey,
                        message: FiberMessage::ChannelNormalOperation(
                            FiberChannelMessage::TxAbort(TxAbort {
                                channel_id: id,
                                message: err.to_string().into_bytes(),
                            }),
                        ),
                    };
                    self.network
                        .send_message(FiberActorMessage::new_command(
                            FiberActorCommand::SendFiberMessage(abort),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
            }
        };

        result
    }

    async fn on_funding_transaction_pending(
        &mut self,
        channel_id: Hash256,
        transaction: Transaction,
        outpoint: OutPoint,
    ) {
        // Just a sanity check to ensure that no two channels are associated with the same outpoint.
        if let Some(old) = self.pending_channels.remove(&outpoint) {
            if old != channel_id {
                panic!(
                    "Trying to associate a new channel id {:?} with the same outpoint {:?} when old channel id is {:?}. Rejecting.",
                    channel_id, outpoint, old
                );
            }
        }
        self.pending_channels.insert(outpoint.clone(), channel_id);
        let transaction = transaction.into_view();
        let tx_hash: Byte32 = transaction.hash();
        debug!(
            "Funding transaction (outpoint {:?}) for channel {:?} is now ready. Broadcast it {:?} now.",
            &outpoint, &channel_id, &tx_hash
        );

        if let Err(err) = self
            .send_tx(transaction, InFlightCkbTxKind::Funding(channel_id))
            .await
        {
            error!("failed to send funding tx: {}", err);
        }
    }

    async fn on_funding_transaction_confirmed(
        &mut self,
        outpoint: OutPoint,
        block_hash: H256,
        tx_index: u32,
        timestamp: u64,
    ) {
        debug!("Funding transaction is confirmed: {:?}", &outpoint);
        let channel_id = match self.pending_channels.remove(&outpoint) {
            Some(channel_id) => channel_id,
            None => {
                warn!(
                    "Funding transaction confirmed for outpoint {:?} but no channel found",
                    &outpoint
                );
                return;
            }
        };
        self.jit.remove_pre_broadcast(&channel_id);
        self.store.delete_pre_broadcast_jit(&channel_id);
        self.send_message_to_channel_actor(
            channel_id,
            None,
            ChannelActorMessage::Event(ChannelEvent::FundingTransactionConfirmed(
                block_hash, tx_index, timestamp,
            )),
        )
        .await;
    }

    async fn on_payment_actor_stopped(
        &mut self,
        myself: FiberActorRef,
        session_key: PaymentSessionKey,
        actor_id: ActorId,
        last_error_packet: Option<TlcErrPacket>,
    ) {
        if self
            .inflight_payments
            .get(&session_key)
            .is_some_and(|actor| actor.get_id() != actor_id)
        {
            return;
        }
        self.inflight_payments.remove(&session_key);
        self.resolve_trampoline_upstream(myself, session_key, last_error_packet)
            .await;
    }

    async fn resolve_trampoline_upstream(
        &mut self,
        _myself: FiberActorRef,
        session_key: PaymentSessionKey,
        last_error_packet: Option<TlcErrPacket>,
    ) {
        // If this payment has associated previous TLCs,
        // meaning it's a trampoline forwarding payment,
        // we need to resolve those upstream TLCs based on the payment outcome.
        let Some(session) = self.store.get_payment_session(session_key) else {
            return;
        };
        // Persisted give-up is not permission to refund an unresolved outgoing TLC.
        if session.effective_status(&self.store) == PaymentStatus::Inflight
            && session.payment_preimage().is_none()
        {
            return;
        }

        #[cfg(test)]
        if self.test_state.trampoline_settlement_paused
            && session.status.is_final()
            && session.request.trampoline_context.is_some()
        {
            debug!("Test paused upstream trampoline settlement for {session_key}");
            return;
        }

        #[cfg(not(target_arch = "wasm32"))]
        if session.status.is_final() && session_key.upstream_tlc_key.is_some() {
            if let Some(port) = self.delivery_port.clone() {
                // The delivery service itself calls NetworkActor during recovery and
                // tenant activation. Await its decision outside this handler so those
                // calls can be served, retrying transient port/timeout failures with
                // bounded exponential backoff so InFlight deliveries do not stall.
                let request = PaymentOutcomeRequest {
                    session_key,
                    payment_status: session.status,
                    failure: session.last_error.clone(),
                    failure_code: session.last_error_code,
                };
                crate::tasks::spawn(async move {
                    const MAX_ATTEMPTS: usize = 5;
                    let mut backoff = Duration::from_millis(500);
                    for attempt in 1..=MAX_ATTEMPTS {
                        match port.decide_payment_outcome(request.clone()).await {
                            Ok(PaymentOutcomeDecision::SettleUpstream) => {
                                let _ = _myself.send_message(FiberActorMessage::new_command(
                                    FiberActorCommand::SettleLspPaymentOutcome {
                                        session: Box::new(session),
                                        last_error_packet,
                                    },
                                ));
                                return;
                            }
                            Ok(PaymentOutcomeDecision::RetryDelivery) => return,
                            Err(error) => {
                                if attempt < MAX_ATTEMPTS {
                                    warn!(
                                        %session_key,
                                        attempt,
                                        %error,
                                        "Retrying hosted payment outcome decision after transient failure"
                                    );
                                    tokio::time::sleep(backoff).await;
                                    backoff = (backoff * 2).min(Duration::from_secs(5));
                                } else {
                                    warn!(
                                        %session_key,
                                        %error,
                                        "Failed to persist hosted payment outcome before upstream settlement"
                                    );
                                }
                            }
                        }
                    }
                });
                return;
            } else if session_key.upstream_tlc_key.is_some() {
                // Hosted delivery port is attached right after NetworkActor starts via
                // SetDeliveryPort. Defer scoped settlements until the port arrives so a
                // Deferred retry is never failed early on restart.
                self.deferred_hosted_trampoline_settlements
                    .insert(session_key);
                return;
            }
        }
        self.settle_payment_outcome(&session, last_error_packet.as_ref())
            .await;
    }

    async fn settle_payment_outcome(
        &mut self,
        session: &PaymentSession,
        last_error_packet: Option<&TlcErrPacket>,
    ) {
        // Pre-broadcast self-funded reserve JIT: durably authorize and broadcast
        // the withheld funding tx ONLY after we have the receiver's valid preimage,
        // and BEFORE settling upstream so both direct and hosted settlement paths
        // secure preimage-backed channel funding on chain first.
        if session.status == PaymentStatus::Success {
            self.maybe_broadcast_pre_broadcast_jit(session).await;
        }
        let payment_hash = session.request.payment_hash;
        let settlement = self
            .settle_trampoline_payment(session, last_error_packet, None)
            .await;
        match settlement {
            Err(error) => {
                warn!(%payment_hash, %error, "Failed to settle upstream trampoline payment");
            }
            Ok(settled_in_store) => {
                #[cfg(not(target_arch = "wasm32"))]
                if session.status.is_final() && settled_in_store {
                    if let Some(port) = self.delivery_port.as_ref() {
                        port.report_settled_payment(SettledPaymentOutcome {
                            session_key: session.session_key(),
                            payment_status: session.status,
                            failure: session.last_error.clone(),
                        });
                    }
                }
                #[cfg(target_arch = "wasm32")]
                let _ = settled_in_store;
            }
        }
    }

    /// Dispatch any still-unsettled upstream trampoline `RemoveTlc` commands.
    /// Returns `Ok(true)` only when every upstream TLC is already persisted as
    /// removed/queued in the store; returns `Ok(false)` when at least one
    /// command was just dispatched to a live `ChannelActor` and awaits persistence.
    async fn settle_trampoline_payment(
        &mut self,
        session: &PaymentSession,
        last_error_packet: Option<&TlcErrPacket>,
        channel_filter: Option<Hash256>,
    ) -> Result<bool, String> {
        let Some(context) = session.request.trampoline_context.as_ref() else {
            return Ok(true);
        };
        let payment_hash = session.request.payment_hash;
        let has_successful_attempt = session.attempts().any(|attempt| attempt.is_success());
        let success_preimage = session
            .payment_preimage()
            .or_else(|| {
                has_successful_attempt
                    .then(|| self.store.get_preimage(&payment_hash))
                    .flatten()
            })
            .filter(|preimage| {
                Hash256::from(context.hash_algorithm.hash(*preimage)) == payment_hash
            });
        if let Some(preimage) = success_preimage {
            // Any valid downstream proof settles upstream, even after partial MPP failure.
            self.store.insert_preimage(payment_hash, preimage);
        } else if has_successful_attempt || session.status == PaymentStatus::Success {
            return Err(format!(
                "successful trampoline attempt has no valid preimage for {payment_hash}"
            ));
        } else if session.status != PaymentStatus::Failed
            || session.has_pending_payment_work(&self.store)
        {
            return Err(format!(
                "trampoline payment {payment_hash} still owns unresolved outgoing work"
            ));
        }

        let mut settlement_errors = Vec::new();
        let mut dispatched_any = false;
        for previous_tlc in &context.previous_tlcs {
            if channel_filter.is_some_and(|channel_id| channel_id != previous_tlc.prev_channel_id)
                || !self
                    .store
                    .get_channel_actor_state(&previous_tlc.prev_channel_id)
                    .is_some_and(|state| {
                        trampoline_upstream_tlc_needs_settlement(&state, payment_hash, previous_tlc)
                    })
            {
                continue;
            }

            let reason = match success_preimage {
                Some(payment_preimage) => {
                    RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill { payment_preimage })
                }
                None => {
                    let Some(shared_secret) = previous_tlc.shared_secret else {
                        settlement_errors.push(format!(
                            "cannot fail upstream trampoline TLC without shared secret: payment_hash={:?}, channel_id={:?}, tlc_id={:?}",
                            payment_hash,
                            previous_tlc.prev_channel_id,
                            previous_tlc.prev_tlc_id
                        ));
                        continue;
                    };
                    let error_code = session
                        .last_error_code
                        .unwrap_or(TlcErrorCode::TemporaryNodeFailure);
                    let inner_error_packet = last_error_packet
                        .map(|packet| packet.onion_packet.clone())
                        .unwrap_or_else(|| {
                            TlcErrPacket::new(TlcErr::new(error_code), &shared_secret).onion_packet
                        });
                    RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new_trampoline_failed(
                        error_code,
                        self.get_public_key(),
                        inner_error_packet,
                        &shared_secret,
                    ))
                }
            };
            let (send, _recv) = oneshot::channel();
            let command = ChannelCommand::RemoveTlc(
                RemoveTlcCommand {
                    id: previous_tlc.prev_tlc_id,
                    reason,
                },
                RpcReplyPort::from(send),
            );
            if let Err(error) = self
                .send_command_to_channel(previous_tlc.prev_channel_id, command)
                .await
            {
                settlement_errors.push(format!(
                    "failed to settle upstream trampoline TLC: payment_hash={:?}, channel_id={:?}, tlc_id={:?}, error={:?}",
                    payment_hash,
                    previous_tlc.prev_channel_id,
                    previous_tlc.prev_tlc_id,
                    error
                ));
                continue;
            }
            dispatched_any = true;
        }
        if settlement_errors.is_empty() {
            Ok(!dispatched_any)
        } else {
            Err(settlement_errors.join("; "))
        }
    }

    async fn recover_trampoline_settlements_for_channel(
        &mut self,
        myself: FiberActorRef,
        channel_id: Hash256,
    ) {
        let Some(payment_hashes) = self.pending_trampoline_settlements.remove(&channel_id) else {
            return;
        };
        for payment_hash in payment_hashes {
            let Some(session) = self.store.get_payment_session(payment_hash) else {
                continue;
            };
            if session.status.is_final() {
                if session.status == PaymentStatus::Success || session.payment_preimage().is_some()
                {
                    self.maybe_broadcast_pre_broadcast_jit(&session).await;
                }
                if payment_hash.upstream_tlc_key.is_some() {
                    self.resolve_trampoline_upstream(myself.clone(), payment_hash, None)
                        .await;
                } else if let Err(error) = self
                    .settle_trampoline_payment(&session, None, Some(channel_id))
                    .await
                {
                    warn!(
                        %payment_hash,
                        %channel_id,
                        %error,
                        "Failed to recover upstream trampoline settlement"
                    );
                    self.pending_trampoline_settlements
                        .entry(channel_id)
                        .or_default()
                        .insert(payment_hash);
                }
            }
        }
    }

    async fn send_message_to_channel_actor(
        &mut self,
        channel_id: Hash256,
        // Sometimes we need to know the remote pubkey in order to send the message to the channel actor.
        peer_pubkey: Option<Pubkey>,
        message: ChannelActorMessage,
    ) {
        match self.channels.get(&channel_id) {
            None => match (message, peer_pubkey) {
                (
                    ChannelActorMessage::PeerMessage(FiberChannelMessage::ReestablishChannelV2(r)),
                    Some(remote_pubkey),
                ) if self.store.get_channel_actor_state(&channel_id).is_some() => {
                    debug!(
                        "Received a ReestablishChannel message for channel {:?} which has persisted state, but no corresponding channel actor, starting it now",
                        &channel_id
                    );
                    match self
                        .restore_offline_channel(remote_pubkey, channel_id)
                        .await
                    {
                        Ok(actor) => {
                            actor
                                .send_message(ChannelActorMessage::PeerMessage(
                                    FiberChannelMessage::ReestablishChannelV2(r),
                                ))
                                .expect("channel actor alive");
                        }
                        Err(e) => {
                            error!("Failed to reestablish channel {:x}: {:?}", &channel_id, &e);
                        }
                    }
                }
                (message, _) => {
                    debug!(
                        "Failed to send message to channel actor: channel {:?} not found, message: {:?}",
                        &channel_id, &message,
                    );
                }
            },
            Some(actor) => {
                // There is a possibility that the channel actor is not alive, but we assume it is
                // alive for this moment. For example, in force shutdown case, the ChannelActor may
                // have already finished its on-chain settlement cleanup and stopped, while
                // NetworkActor has not yet processed ChannelActorStopped and removed it from
                // `channels`. We may still try to send another event message to that stopped actor.
                //
                // In short, it's safer to ignore sending message failure from NetworkActor
                // to ChannelActor, since NetworkActor is responsible for multiple channels and a lot of stuff.
                let _ = actor.send_message(message);
            }
        }
    }

    fn get_cached_channel_funding_lock_script(
        &mut self,
        channel_id: Hash256,
        state: &ChannelActorState,
    ) -> Script {
        if self.channels.contains_key(&channel_id) {
            self.channels_funding_lock_script_cache
                .entry(channel_id)
                .or_insert_with(|| state.get_funding_lock_script())
                .to_owned()
        } else {
            // To prevent potential memory leak, we do not cache this branch
            tracing::warn!("Get funding lock script for unknown channel {channel_id:?}");
            state.get_funding_lock_script()
        }
    }
}

pub struct NetworkActorStartArguments {
    pub config: FiberConfig,
    pub tracker: TaskTracker,
    pub default_shutdown_script: Script,
}

#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
pub(crate) struct HostedTenantActorStartArguments {
    pub config: FiberConfig,
    pub default_shutdown_script: Script,
}

/// A local-only Fiber data-plane actor for one hosted tenant.
///
/// It drives the shared data-plane core directly, without constructing
/// or wrapping a public `NetworkActor`. Its only available peer is the public
/// LSP node through an in-process transport.
#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
pub(crate) struct HostedTenantActor<S, C> {
    core: FiberActorCore<S, C>,
}

#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
impl<S, C> HostedTenantActor<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    pub(crate) fn new(core: FiberActorCore<S, C>) -> Self {
        Self { core }
    }

    async fn build_state(
        &self,
        myself: ActorRef<FiberActorMessage>,
        args: HostedTenantActorStartArguments,
    ) -> Result<FiberActorState<S, C>, ActorProcessingErr> {
        let HostedTenantActorStartArguments {
            config,
            default_shutdown_script,
        } = args;
        let kp = config
            .read_or_generate_secret_key()
            .map_err(|error| format!("failed to read hosted tenant secret key: {error}"))?;
        let private_key: Privkey = <[u8; 32]>::try_from(kp.as_ref())
            .expect("valid length for hosted tenant key")
            .into();
        let mut entropy_rand = [0u8; 32];
        getrandom::fill(&mut entropy_rand).expect("getrandom fill should not fail");
        let entropy = blake2b_hash_with_salt(
            [kp.as_ref(), entropy_rand.as_slice()].concat().as_slice(),
            b"FIBER_NETWORK_ENTROPY",
        );
        let state = self.core.build_actor_state(
            &config,
            FiberActorStateArgs {
                private_key,
                entropy,
                default_shutdown_script,
                network: FiberActorRef::from_fiber(&myself),
                peer_channel_index: PeerChannelIndex::build(&self.core.store),
                features: config.gen_node_features(),
            },
        );
        Ok(state)
    }
}

#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
#[async_trait::async_trait]
impl<S, C> Actor for HostedTenantActor<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    type Msg = FiberActorMessage;
    type State = FiberActorState<S, C>;
    type Arguments = HostedTenantActorStartArguments;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        self.build_state(myself, args).await
    }

    async fn post_start(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        state.promote_authorized_pre_broadcast_jits();
        let payment_hashes = state.restore_persisted_offline_channels().await;
        state.restore_persisted_jit();
        let fiber_myself = FiberActorRef::from_fiber(&myself);
        state.restore_persisted_jit_offline_state(&fiber_myself);
        state.recover_pre_broadcast_jits().await;
        myself.send_interval(CHECK_CHANNELS_INTERVAL, || {
            FiberActorMessage::new_command(FiberActorCommand::CheckChannels)
        });
        myself.send_interval(CHECK_CHANNELS_SHUTDOWN_INTERVAL, || {
            FiberActorMessage::new_command(FiberActorCommand::CheckChannelsShutdown)
        });
        self.core
            .recover_persisted_payments(&fiber_myself, state, payment_hashes)
            .await;
        state
            .drain_jit_pumps(&fiber_myself, self.core.network_graph.clone())
            .await;
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if !matches!(
            &message,
            FiberActorMessage::Command(
                FiberActorCommand::GetHostedTenantActivity(_)
                    | FiberActorCommand::TryStopHostedTenantIfIdle { .. }
                    | FiberActorCommand::FinishTryStopHostedTenantIfIdle { .. }
            )
        ) {
            state.hosted_activity_epoch = state.hosted_activity_epoch.wrapping_add(1);
        }
        match message {
            FiberActorMessage::Event(event) => {
                if let Err(error) = self
                    .core
                    .handle_event(FiberActorRef::from_fiber(&myself), state, event)
                    .await
                {
                    error!("Failed to handle hosted tenant event: {error}");
                }
            }
            FiberActorMessage::Command(command) => {
                if let Err(error) = self
                    .core
                    .handle_command(FiberActorRef::from_fiber(&myself), state, command)
                    .await
                {
                    error!("Failed to handle hosted tenant command: {error}");
                }
            }
            FiberActorMessage::Notification(event) => {
                if let Err(error) = self.core.event_sender.send(event).await {
                    error!("Failed to notify hosted tenant observer: {error}");
                }
            }
        }
        Ok(())
    }

    async fn post_stop(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        stop_children_and_wait_all(
            &myself.get_cell(),
            Some("Hosted tenant actor stopped".to_string()),
            None,
        )
        .await;
        // Re-read after channel writers stop to avoid overwriting newer state.
        state.persist_live_channels_offline_for_shutdown();
        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: SupervisionEvent,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        // Channel, payment, and transaction-tracing actors are linked children. A child finishing
        // its work must not stop the tenant data-plane actor that owns all of the other channels.
        match message {
            SupervisionEvent::ActorTerminated(who, _state, reason) => {
                debug!(
                    "Hosted tenant child {:?} terminated with reason {:?}",
                    who, reason
                );
            }
            SupervisionEvent::ActorFailed(who, error) => {
                state
                    .channels
                    .retain(|_, actor| actor.get_id() != who.get_id());
                state
                    .inflight_payments
                    .retain(|_, actor| actor.get_id() != who.get_id());
                state
                    .inflight_tracers
                    .retain(|_, actor| actor.get_id() != who.get_id());
                log_actor_failed(who, error);
            }
            _ => {}
        }
        Ok(())
    }
}

#[cfg(unix)]
fn configure_listen_tcp_socket(
    socket: tentacle::service::TcpSocket,
    context: tentacle::service::TransformerContext,
) -> std::io::Result<tentacle::service::TcpSocket> {
    if context.state == tentacle::service::SocketState::Listen {
        // Tentacle 0.7.8 stopped enabling SO_REUSEADDR by default on listening sockets.
        // Re-enable it on Unix so node restarts can rebind their configured P2P port while
        // previous connections remain in TIME_WAIT / FIN_WAIT1.
        socket2::SockRef::from(&socket).set_reuse_address(true)?;
    }
    Ok(socket)
}

#[cfg(not(target_arch = "wasm32"))]
fn configure_tentacle_service_builder<K: tentacle::secio::KeyProvider>(
    builder: ServiceBuilder<K>,
) -> ServiceBuilder<K> {
    #[cfg(unix)]
    let builder = builder
        .tcp_config(configure_listen_tcp_socket)
        .tcp_config_on_ws(configure_listen_tcp_socket);
    builder
}

#[async_trait::async_trait]
impl<S, C> Actor for NetworkActor<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    type Msg = NetworkActorMessage;
    type State = NetworkActorState<S, C>;
    type Arguments = NetworkActorStartArguments;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let NetworkActorStartArguments {
            config,
            #[cfg(not(target_arch = "wasm32"))]
            tracker,
            default_shutdown_script,
            ..
        } = args;
        let kp = config
            .read_or_generate_secret_key()
            .expect("read or generate secret key");
        let private_key: Privkey = <[u8; 32]>::try_from(kp.as_ref())
            .expect("valid length for key")
            .into();
        let mut entropy_rand = [0u8; 32];
        getrandom::fill(&mut entropy_rand).expect("getrandom fill should not fail");
        let entropy = blake2b_hash_with_salt(
            [kp.as_ref(), entropy_rand.as_slice()].concat().as_slice(),
            b"FIBER_NETWORK_ENTROPY",
        );
        let secio_kp = SecioKeyPair::from(kp);
        let secio_pk = secio_kp.public_key();
        let my_peer_id: PeerId = PeerId::from(secio_pk);
        let peer_message_policy = Arc::new(StdMutex::new(PeerMessagePolicy::new(
            config.peer_message_policy,
        )));
        let handle = NetworkServiceHandle::new(myself.clone(), peer_message_policy.clone());
        let fiber_handle = FiberProtocolHandle::from(&handle);
        let peer_channel_index = PeerChannelIndex::build(&self.core.store);

        // Conditionally start GossipService based on sync_network_graph config
        let (gossip_actor, gossip_handle_opt) = if config.sync_network_graph() {
            let mut gossip_config = GossipConfig::from(&config);
            gossip_config.pubkey = Some(private_key.pubkey());
            let (gossip_service, gossip_handle) = GossipService::start(
                gossip_config,
                self.core.store.clone(),
                self.core.chain_actor.clone(),
                self.core.chain_client.clone(),
                Some(myself.clone()),
                peer_channel_index.clone(),
                myself.get_cell(),
            )
            .await;

            let graph_subscribing_cursor = get_latest_startup_broadcast_message_cursor(
                &self.core.store,
                Some(&private_key.pubkey()),
            )
            .go_back_for_some_time(MAX_GRAPH_MISSING_BROADCAST_MESSAGE_TIMESTAMP_DRIFT);

            gossip_service
                .get_subscriber()
                .subscribe(graph_subscribing_cursor, myself.clone(), |m| {
                    Some(NetworkActorMessage::new_event(
                        PublicNetworkEvent::GossipMessageUpdates(m),
                    ))
                })
                .await
                .expect("subscribe to gossip store updates");
            (Some(gossip_handle.actor().clone()), Some(gossip_handle))
        } else {
            info!("Gossip network synchronization is disabled (sync_network_graph = false)");
            (None, None)
        };

        // Build service with or without gossip protocol based on configuration
        #[cfg(not(target_arch = "wasm32"))]
        let mut service = {
            let mut builder = configure_tentacle_service_builder(ServiceBuilder::default())
                .insert_protocol(fiber_handle.create_meta())
                .handshake_type(secio_kp.into());
            if let Some(gossip_handle) = gossip_handle_opt {
                builder = builder.insert_protocol(gossip_handle.create_meta());
            }

            // Set SOCKS5 proxy config
            if let Some(proxy_url) = &config.proxy.proxy_url {
                match super::proxy::check_proxy_url(proxy_url) {
                    Ok(()) => {
                        builder = builder
                            .tcp_proxy_config(proxy_url)
                            .tcp_proxy_random_auth(config.proxy.proxy_random_auth);
                        info!(
                            "Set tcp_proxy_config: {:?}, proxy_random_auth: {}",
                            proxy_url, config.proxy.proxy_random_auth
                        );
                    }
                    Err(err) => {
                        error!(
                            "Invalid proxy_url in config, skipping tcp_proxy_config. proxy_url={:?}, error={}",
                            proxy_url, err
                        );
                    }
                }
            }

            // Set onion proxy config (for .onion address connections via Tor SOCKS5)
            let onion_proxy_url = config.onion.onion_server.clone().map(|s| {
                if s.starts_with("socks5://") {
                    s
                } else {
                    format!("socks5://{}", s)
                }
            });
            if let Some(ref onion_proxy_url) = onion_proxy_url {
                use crate::fiber::proxy::check_proxy_url;

                check_proxy_url(onion_proxy_url)
                    .map_err(|e| anyhow::anyhow!("Invalid onion proxy url: {}", e))?;

                info!("Set tcp_onion_config: {:?}", onion_proxy_url);
                builder = builder.tcp_onion_config(onion_proxy_url);
            }

            builder.build(handle)
        };
        #[cfg(target_arch = "wasm32")]
        let mut service = {
            let mut builder = ServiceBuilder::default()
                .insert_protocol(fiber_handle.create_meta())
                .handshake_type(secio_kp.into())
                // Sets forever to true so the network service won't be shutdown due to no incoming connections
                .forever(true);
            if let Some(gossip_handle) = gossip_handle_opt {
                builder = builder.insert_protocol(gossip_handle.create_meta());
            }
            builder.build(handle)
        };

        let mut announced_addrs = Vec::with_capacity(config.announced_addrs.len() + 1);

        #[cfg(not(target_arch = "wasm32"))]
        let listening_addr = {
            let mut addresses_to_listen = config
                .listening_addrs()
                .into_iter()
                .map(|addr| MultiAddr::from_str(addr).expect("valid tentacle listening address"))
                .collect::<Vec<_>>();
            if config.reuse_port_for_websocket {
                // Re-use the same port for websocket
                let ws_listens = addresses_to_listen
                    .iter()
                    .cloned()
                    .filter_map(|mut addr| {
                        if matches!(find_type(&addr), TransportType::Tcp) {
                            addr.push(Protocol::Ws);
                            Some(addr)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();
                addresses_to_listen.extend(ws_listens);
            }
            let mut listening_addr = vec![];
            for addr in addresses_to_listen.into_iter() {
                let mut current_addr = service.listen(addr).await.expect("listen tentacle");

                current_addr.push(Protocol::P2P(Cow::Owned(my_peer_id.clone().into_bytes())));
                if config.announce_listening_addr() {
                    announced_addrs.push(current_addr.clone());
                }
                listening_addr.push(current_addr);
            }

            listening_addr
        };
        #[cfg(target_arch = "wasm32")]
        // There is no listening_addr on wasm, since it can't listen to anything
        let listening_addr = vec![];
        for announced_addr in &config.announced_addrs {
            let mut multiaddr =
                MultiAddr::from_str(announced_addr.as_str()).expect("valid announced listen addr");
            match multiaddr.pop() {
                Some(Protocol::P2P(c)) if c.as_ref() != my_peer_id.as_bytes() => {
                    panic!(
                        "Announced listen addr is using invalid peer id: announced addr {}, actual peer id {:?}",
                        announced_addr, my_peer_id
                    );
                }
                Some(Protocol::P2P(_)) => {
                    // Peer id matches, continue.
                }
                Some(component) => {
                    // Push this unrecognized component back to the multiaddr.
                    multiaddr.push(component);
                }
                None => {
                    // Should never happen
                }
            }
            // Push our peer id to the multiaddr.
            multiaddr.push(Protocol::P2P(Cow::Owned(my_peer_id.clone().into_bytes())));
            announced_addrs.push(multiaddr);
        }

        if !config.announce_private_addr.unwrap_or_default() {
            announced_addrs.retain(crate::utils::is_addr_reachable);
        }

        // Start Tor onion hidden service if configured
        #[cfg(not(target_arch = "wasm32"))]
        let onion_service_token = if config.onion.listen_on_onion {
            match self
                .core
                .start_onion_service(
                    &config,
                    &listening_addr,
                    &my_peer_id,
                    &tracker,
                    myself.clone(),
                )
                .await
            {
                Ok(Some((addr, token))) => {
                    info!("Onion service address: {}", addr);
                    announced_addrs.push(addr);
                    Some(token)
                }
                Ok(None) => {
                    info!("Onion service not started: missing onion_server or proxy_url");
                    None
                }
                Err(err) => {
                    error!("Failed to start onion service: {}", err);
                    None
                }
            }
        } else {
            None
        };

        #[cfg(not(target_arch = "wasm32"))]
        info!(
            "Started listening tentacle on {:?}, peer id {:?}, announced addresses {:?}",
            &listening_addr, &my_peer_id, &announced_addrs
        );

        #[cfg(target_arch = "wasm32")]
        info!(
            "Started fiber network service peer id {:?}, announced addresses {:?}",
            &my_peer_id, &announced_addrs
        );
        let control = service.control().to_owned();
        myself
            .send_message(NetworkActorMessage::new_notification(
                NetworkServiceEvent::NetworkStarted(
                    private_key.pubkey(),
                    listening_addr.clone(),
                    announced_addrs.clone(),
                ),
            ))
            .expect(ASSUME_NETWORK_MYSELF_ALIVE);

        #[cfg(not(target_arch = "wasm32"))]
        tracker.spawn(async move {
            service.run().await;
            debug!("Tentacle service stopped");
        });
        #[cfg(target_arch = "wasm32")]
        crate::tasks::spawn(async move {
            service.run().await;
            debug!("Tentacle service stopped");
        });
        let features = config.gen_node_features();
        let state_to_be_persisted = self
            .core
            .store
            .get_network_actor_state(&private_key.pubkey())
            .unwrap_or_default();
        let fiber = self.core.build_actor_state(
            &config,
            FiberActorStateArgs {
                private_key,
                entropy,
                default_shutdown_script,
                network: FiberActorRef::from_network(&myself),
                peer_channel_index,
                features,
            },
        );
        let synced_to_graph = gossip_actor.as_ref().map(|_| false);
        let public = PublicNetworkRuntimeState {
            state_to_be_persisted,
            node_name: config.announced_node_name,
            announced_addrs,
            auto_announce: config.auto_announce_node(),
            last_node_announcement_message: None,
            control,
            peer_message_policy,
            #[cfg(not(target_arch = "wasm32"))]
            onion_service_token,
            peer_session_map: Default::default(),
            pending_save_peer_addresses: Default::default(),
            gossip_actor,
            synced_to_graph,
            max_inbound_peers: config.max_inbound_peers(),
            min_outbound_peers: config.min_outbound_peers(),
            enable_peer_reconnect_backoff: config.enable_peer_reconnect_backoff(),
            peer_reconnect_backoff_attempts: Default::default(),
            requested_disconnect_peers: Default::default(),
        };
        let mut state = NetworkActorState { fiber, public };

        if let Some(node_announcement) = state.get_or_create_new_node_announcement_message() {
            let mut graph = self.core.network_graph.write().await;
            graph.process_node_announcement(node_announcement);
        }
        let announce_node_interval_seconds = config.announce_node_interval_seconds();
        if announce_node_interval_seconds > 0 {
            myself.send_interval(Duration::from_secs(announce_node_interval_seconds), || {
                NetworkActorMessage::new_command(PublicNetworkCommand::BroadcastLocalInfo(
                    LocalInfoKind::NodeAnnouncement,
                ))
            });
        }

        // Persist initial network actor state.
        state.persist_state();

        for bootnode in &config.bootnode_addrs {
            match Multiaddr::from_str(bootnode.as_str()) {
                Ok(addr) => {
                    myself
                        .send_message(NetworkActorMessage::new_command(
                            PublicNetworkCommand::ConnectPeer(
                                addr,
                                false,
                                PeerConnectSource::Automatic,
                                None,
                            ),
                        ))
                        .expect(ASSUME_NETWORK_MYSELF_ALIVE);
                }
                Err(err) => {
                    error!("Failed to parse bootnode address {:?}: {}", bootnode, err);
                }
            }
        }

        Ok(state)
    }

    async fn post_start(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        state.fiber.promote_authorized_pre_broadcast_jits();
        let payment_hashes = state.fiber.restore_persisted_offline_channels().await;
        state.fiber.restore_persisted_jit();
        let fiber_myself = FiberActorRef::from_network(&myself);
        state
            .fiber
            .restore_persisted_jit_offline_state(&fiber_myself);
        state.fiber.recover_pre_broadcast_jits().await;

        // MAINTAINING_CONNECTIONS_INTERVAL is long, we need to trigger when start
        myself
            .send_message(NetworkActorMessage::new_command(
                PublicNetworkCommand::MaintainConnections,
            ))
            .expect(ASSUME_NETWORK_MYSELF_ALIVE);
        myself.send_interval(MAINTAINING_CONNECTIONS_INTERVAL, || {
            NetworkActorMessage::new_command(PublicNetworkCommand::MaintainConnections)
        });
        myself.send_interval(CHECK_CHANNELS_INTERVAL, || {
            NetworkActorMessage::new_command(FiberActorCommand::CheckChannels)
        });
        myself.send_interval(CHECK_CHANNELS_SHUTDOWN_INTERVAL, || {
            NetworkActorMessage::new_command(FiberActorCommand::CheckChannelsShutdown)
        });

        self.core
            .recover_persisted_payments(&fiber_myself, &mut state.fiber, payment_hashes)
            .await;
        state
            .fiber
            .drain_jit_pumps(&fiber_myself, self.core.network_graph.clone())
            .await;
        debug_event!(fiber_myself, "network actor started");
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "NetworkActor",
            message.to_string(),
            "fiber.network_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            NetworkActorMessage::PublicEvent(event) => {
                if let Err(err) = Box::pin(self.handle_public_event(myself, state, event)).await {
                    error!("Failed to handle fiber network event: {}", err);
                }
            }
            NetworkActorMessage::PublicCommand(command) => {
                if let Err(err) = Box::pin(self.handle_public_command(myself, state, command)).await
                {
                    error!("Failed to handle fiber network command: {}", err);
                }
            }
            NetworkActorMessage::Fiber(FiberActorMessage::Command(command)) => {
                if let Err(err) = self
                    .core
                    .handle_command(
                        FiberActorRef::from_network(&myself),
                        &mut state.fiber,
                        command,
                    )
                    .await
                {
                    error!("Failed to handle Fiber core command: {}", err);
                }
            }
            NetworkActorMessage::Fiber(FiberActorMessage::Event(event)) => {
                if let Err(err) = self
                    .core
                    .handle_event(
                        FiberActorRef::from_network(&myself),
                        &mut state.fiber,
                        event,
                    )
                    .await
                {
                    error!("Failed to handle Fiber core event: {}", err);
                }
            }
            NetworkActorMessage::Fiber(FiberActorMessage::Notification(event)) => {
                #[cfg(not(target_arch = "wasm32"))]
                if let Some(port) = state.fiber.delivery_port.as_ref() {
                    // Only report single-hop ChannelOnline / ChannelOffline from ChannelActor;
                    // do not report two-hop ChannelReady, which can be reordered behind ChannelOffline.
                    match &event {
                        NetworkServiceEvent::ChannelOnline(pubkey, channel_id, ..) => {
                            port.report_tenant_channel(*pubkey, *channel_id, true);
                        }
                        NetworkServiceEvent::ChannelOffline(pubkey, channel_id, ..) => {
                            port.report_tenant_channel(*pubkey, *channel_id, false);
                        }
                        _ => {}
                    }
                }
                if let Err(err) = self.core.event_sender.send(event).await {
                    error!("Failed to notify outside observers: {}", err);
                }
            }
        }
        Ok(())
    }

    async fn post_stop(
        &self,
        myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        // Cancel the onion service background task if running
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(token) = state.public.onion_service_token.take() {
            debug!("Cancelling onion service...");
            token.cancel();
        }
        myself
            .get_cell()
            .stop_children_and_wait(Some("Network actor stopped".to_string()), None)
            .await;

        // Re-read after channel writers stop to avoid overwriting newer state.
        state.fiber.persist_live_channels_offline_for_shutdown();

        if let Err(err) = state.public.control.close().await {
            error!("Failed to close tentacle service: {}", err);
        }
        let local_pubkey = state.fiber.get_public_key();
        debug!("Saving network actor state for {:?}", local_pubkey);
        state.persist_state();
        debug!("Network service for {:?} shutdown", local_pubkey);
        // The event receiver may have been closed already.
        // We ignore the error here.
        let _ = self
            .core
            .event_sender
            .send(NetworkServiceEvent::NetworkStopped(local_pubkey))
            .await;
        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: SupervisionEvent,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            SupervisionEvent::ActorTerminated(who, _state, reason) => {
                debug!("Actor {:?} terminated with reason {:?}", who, reason);
            }
            SupervisionEvent::ActorFailed(who, err) => {
                state
                    .fiber
                    .inflight_payments
                    .retain(|_, actor| actor.get_id() != who.get_id());
                log_actor_failed(who, err);
            }
            _ => {}
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
struct FiberProtocolHandle {
    actor: ActorRef<NetworkActorMessage>,
    peer_message_policy: Arc<StdMutex<PeerMessagePolicy>>,
}

impl FiberProtocolHandle {
    fn create_meta(self) -> ProtocolMeta {
        MetaBuilder::new()
            .id(FIBER_PROTOCOL_ID)
            .codec(move || {
                Box::new(
                    length_delimited::Builder::new()
                        .max_frame_length(MAX_SERVICE_PROTOCOAL_DATA_SIZE)
                        .new_codec(),
                )
            })
            .service_handle(move || {
                let handle = Box::new(self);
                ProtocolHandle::Callback(handle)
            })
            .build()
    }
}

#[async_trait]
impl ServiceProtocol for FiberProtocolHandle {
    async fn init(&mut self, _context: &mut ProtocolContext) {}

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, _version: &str) {
        let _session = context.session;
        if let Some(remote_pubkey) = context.session.remote_pubkey.clone() {
            let pubkey = super::types::pubkey_from_tentacle(remote_pubkey);
            let banned = self
                .peer_message_policy
                .lock()
                .expect("peer message policy lock")
                .is_banned(&pubkey, now_timestamp_as_millis_u64());
            if banned {
                debug!(
                    peer = format!("{pubkey:?}"),
                    session = format!("{:?}", context.session.id),
                    "Disconnecting peer while its Fiber message ban is active"
                );
                if let Err(err) = context.disconnect(context.session.id).await {
                    error!(
                        peer = format!("{pubkey:?}"),
                        %err,
                        "Failed to disconnect peer with active Fiber message ban"
                    );
                }
                return;
            }
            try_send_actor_message(
                &self.actor,
                NetworkActorMessage::new_event(PublicNetworkEvent::PeerConnected(
                    pubkey,
                    context.session.clone(),
                )),
            );
        } else {
            warn!("Peer connected without remote pubkey {:?}", context.session);
        }
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        match context.session.remote_pubkey.as_ref() {
            Some(pubkey) => {
                try_send_actor_message(
                    &self.actor,
                    NetworkActorMessage::new_event(PublicNetworkEvent::PeerDisconnected(
                        super::types::pubkey_from_tentacle(pubkey.clone()),
                        context.session.clone(),
                    )),
                );
            }
            None => {
                debug!(
                    "Peer disconnected without remote pubkey {:?}",
                    context.session
                );
            }
        }
    }

    async fn received(&mut self, context: ProtocolContextMutRef<'_>, data: Bytes) {
        let Some(remote_pubkey) = context.session.remote_pubkey.clone() else {
            debug!(
                "Received message without remote pubkey {:?}",
                context.session
            );
            return;
        };
        let pubkey = super::types::pubkey_from_tentacle(remote_pubkey);
        let now_ms = now_timestamp_as_millis_u64();
        let admission = admit_inbound_fiber_message(
            &self.peer_message_policy,
            &pubkey,
            data.len() as u64,
            now_ms,
        );
        let permit = match admission {
            InboundFiberAdmission::Admitted(permit) => permit,
            InboundFiberAdmission::Disconnect => {
                debug!(
                    peer = format!("{pubkey:?}"),
                    "Disconnecting Fiber peer after ingress admission overflow"
                );
                if let Err(err) = context.disconnect(context.session.id).await {
                    error!(
                        peer = format!("{pubkey:?}"),
                        %err,
                        "Failed to disconnect Fiber peer after ingress admission overflow"
                    );
                }
                return;
            }
            InboundFiberAdmission::Ban => {
                debug!(
                    peer = format!("{pubkey:?}"),
                    "Disconnecting peer after repeated Fiber message rate-limit violations"
                );
                if let Err(err) = context.disconnect(context.session.id).await {
                    error!(
                        peer = format!("{pubkey:?}"),
                        %err,
                        "Failed to disconnect rate-limited Fiber peer"
                    );
                }
                return;
            }
        };

        let msg = match FiberMessage::from_molecule_slice(&data) {
            Ok(msg) => msg,
            Err(err) => {
                let banned = self
                    .peer_message_policy
                    .lock()
                    .expect("peer message policy lock")
                    .record_invalid(&pubkey, now_ms);
                debug!(
                    peer = format!("{pubkey:?}"),
                    %err,
                    banned,
                    "Dropping malformed Fiber message"
                );
                if banned {
                    if let Err(disconnect_err) = context.disconnect(context.session.id).await {
                        error!(
                            peer = format!("{pubkey:?}"),
                            %disconnect_err,
                            "Failed to disconnect peer sending malformed Fiber messages"
                        );
                    }
                }
                return;
            }
        };
        try_send_actor_message(
            &self.actor,
            NetworkActorMessage::new_event(PublicNetworkEvent::FiberMessage(
                pubkey,
                msg,
                Some(permit),
            )),
        );
    }

    async fn notify(&mut self, _context: &mut ProtocolContext, _token: u64) {}
}

#[derive(Clone, Debug)]
struct NetworkServiceHandle {
    actor: ActorRef<NetworkActorMessage>,
    peer_message_policy: Arc<StdMutex<PeerMessagePolicy>>,
}

impl NetworkServiceHandle {
    fn new(
        actor: ActorRef<NetworkActorMessage>,
        peer_message_policy: Arc<StdMutex<PeerMessagePolicy>>,
    ) -> Self {
        NetworkServiceHandle {
            actor,
            peer_message_policy,
        }
    }
}

impl From<&NetworkServiceHandle> for FiberProtocolHandle {
    fn from(handle: &NetworkServiceHandle) -> Self {
        FiberProtocolHandle {
            actor: handle.actor.clone(),
            peer_message_policy: handle.peer_message_policy.clone(),
        }
    }
}

#[async_trait]
impl ServiceHandle for NetworkServiceHandle {
    async fn handle_error(&mut self, _context: &mut ServiceContext, error: ServiceError) {
        debug!("Service error: {:?}", error);
        if let ServiceError::DialerError { address, error } = &error {
            if let Some(peer_id) = extract_peer_id(address) {
                try_send_actor_message(
                    &self.actor,
                    NetworkActorMessage::new_command(
                        PublicNetworkCommand::RemovePendingSavePeerAddress(peer_id.clone()),
                    ),
                );
                debug!(
                    "DialerError for peer {:?} address {:?}: {:?}",
                    peer_id, address, error
                );
                try_send_actor_message(
                    &self.actor,
                    NetworkActorMessage::new_command(
                        PublicNetworkCommand::SeedPeerReconnectBackoff(
                            peer_id,
                            PeerReconnectTrigger::DialError,
                        ),
                    ),
                );
            } else {
                debug!(
                    "DialerError on address {:?} without peer id: {:?}",
                    address, error
                );
            }
        }
        // TODO
        // ServiceError::ProtocolError => ban peer
    }

    async fn handle_event(&mut self, _context: &mut ServiceContext, event: ServiceEvent) {
        debug!("Service event: {:?}", event);
    }
}

// If we are closing the whole network service, we may have already stopped the network actor.
// In that case the send_message will fail.
// Ideally, we should close tentacle network service first, then stop the network actor.
// But ractor provides only api for `post_stop` instead of `pre_stop`.
fn try_send_actor_message(actor: &ActorRef<NetworkActorMessage>, message: NetworkActorMessage) {
    let _ = actor.send_message(message);
}

#[allow(clippy::too_many_arguments)]
pub async fn start_network<
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
>(
    signing_events: crate::signing::ChannelSigningEvents,
    config: FiberConfig,
    chain_client: C,
    chain_actor: ActorRef<CkbChainMessage>,
    event_sender: mpsc::Sender<NetworkServiceEvent>,
    tracker: TaskTracker,
    root_actor: ActorCell,
    store: S,
    store_actor: Option<ActorRef<StoreActorMessage>>,
    network_graph: Arc<RwLock<NetworkGraph<S>>>,
    default_shutdown_script: Script,
) -> ActorRef<NetworkActorMessage> {
    let my_pubkey = config.public_key();

    let (actor, _handle) = Actor::spawn_linked(
        Some(format!("Network {:?}", my_pubkey)),
        NetworkActor::new(
            event_sender,
            chain_actor,
            store,
            store_actor,
            network_graph,
            chain_client,
        )
        .with_signing_events(signing_events),
        NetworkActorStartArguments {
            config,
            tracker,
            default_shutdown_script,
        },
        root_actor,
    )
    .await
    .expect("Failed to start network actor");

    actor
}

#[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn start_hosted_tenant_actor<
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
>(
    signing_events: crate::signing::ChannelSigningEvents,
    config: FiberConfig,
    chain_client: C,
    chain_actor: ActorRef<CkbChainMessage>,
    event_sender: mpsc::Sender<NetworkServiceEvent>,
    root_actor: ActorCell,
    store: S,
    store_actor: Option<ActorRef<StoreActorMessage>>,
    network_graph: Arc<RwLock<NetworkGraph<S>>>,
    default_shutdown_script: Script,
) -> Result<FiberActorRef, String> {
    let actor_name = format!(
        "HostedTenant {:?}",
        config
            .try_public_key()
            .map_err(|error| format!("failed to read hosted tenant key: {error}"))?
    );
    Actor::spawn_linked(
        Some(actor_name),
        HostedTenantActor::new(
            FiberActorCore::new(
                event_sender,
                chain_actor,
                store,
                store_actor,
                network_graph,
                chain_client,
            )
            .with_signing_events(signing_events),
        ),
        HostedTenantActorStartArguments {
            config,
            default_shutdown_script,
        },
        root_actor,
    )
    .await
    .map(|(actor, _)| FiberActorRef::from_fiber(&actor))
    .map_err(|error| format!("failed to start hosted tenant actor: {error}"))
}

pub(crate) fn find_type(addr: &Multiaddr) -> TransportType {
    let mut iter = addr.iter();

    iter.find_map(|proto| match proto {
        Protocol::Ws => Some(TransportType::Ws),
        Protocol::Wss => Some(TransportType::Wss),
        Protocol::Onion3(_) => Some(TransportType::Onion),
        _ => None,
    })
    .unwrap_or(TransportType::Tcp)
}

pub(crate) fn select_connect_peer_address<I>(
    addresses: I,
    addr_type: Option<TransportType>,
) -> Option<Multiaddr>
where
    I: IntoIterator<Item = Multiaddr>,
{
    let mut rng = rand::rng();

    match addr_type {
        Some(transport) => addresses
            .into_iter()
            .filter(|addr| find_type(addr) == transport)
            .choose(&mut rng),
        None => addresses
            .into_iter()
            .filter(target_default_transport_matches)
            .choose(&mut rng),
    }
}

#[cfg(target_arch = "wasm32")]
fn target_default_transport_matches(addr: &Multiaddr) -> bool {
    matches!(find_type(addr), TransportType::Ws | TransportType::Wss)
}

#[cfg(not(target_arch = "wasm32"))]
fn target_default_transport_matches(addr: &Multiaddr) -> bool {
    find_type(addr) == TransportType::Tcp
}

struct ToBeAcceptedChannels {
    total_number_limit: usize,
    total_bytes_limit: usize,
    ttl_ms: u64,
    map: HashMap<Hash256, (Pubkey, PendingOpenChannel)>,
}

#[derive(Debug, Clone)]
struct PendingOpenChannel {
    open_channel: OpenChannelV2,
    created_at: u64,
}

struct ValidatedInboundAcceptParameters {
    funding_amount: u128,
    reserved_ckb_amount: u64,
    shutdown_script: Script,
    tlc_expiry_delta: u64,
    tlc_fee_proportional_millionths: u128,
    max_tlc_number_in_flight: u64,
}

impl Default for ToBeAcceptedChannels {
    fn default() -> Self {
        Self {
            total_number_limit: usize::MAX,
            total_bytes_limit: usize::MAX,
            ttl_ms: DEFAULT_TO_BE_ACCEPTED_CHANNEL_TTL_MS,
            map: HashMap::default(),
        }
    }
}

// Remember to sync fiber/config.rs
const DEFAULT_TO_BE_ACCEPTED_CHANNELS_NUMBER_LIMIT: usize = 20;
// Remember to sync fiber/config.rs. 50KB.
const DEFAULT_TO_BE_ACCEPTED_CHANNELS_BYTES_LIMIT: usize = 51200;
// Remember to sync fiber/config.rs
const DEFAULT_PENDING_CHANNELS_NUMBER_LIMIT: usize = 100;
const DEFAULT_TO_BE_ACCEPTED_CHANNEL_TTL_MS: u64 = 300_000;

impl ToBeAcceptedChannels {
    fn new_with_config(config: &FiberConfig) -> Self {
        let ttl_ms = config
            .funding_timeout_seconds
            .saturating_mul(1_000)
            .max(1_000);
        Self {
            total_number_limit: config
                .to_be_accepted_channels_number_limit
                .unwrap_or(DEFAULT_TO_BE_ACCEPTED_CHANNELS_NUMBER_LIMIT),
            total_bytes_limit: config
                .to_be_accepted_channels_bytes_limit
                .unwrap_or(DEFAULT_TO_BE_ACCEPTED_CHANNELS_BYTES_LIMIT),
            ttl_ms,
            map: HashMap::default(),
        }
    }

    fn prune_expired(&mut self, now_ms: u64) -> Vec<Hash256> {
        let expired: Vec<Hash256> = self
            .map
            .iter()
            .filter(|(_, (_, entry))| now_ms.saturating_sub(entry.created_at) >= self.ttl_ms)
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            self.map.remove(id);
        }
        expired
    }

    fn remove(&mut self, id: &Hash256) -> Option<(Pubkey, PendingOpenChannel)> {
        self.map.remove(id)
    }

    fn pending_accept_count(&self, pubkey: &Pubkey) -> usize {
        self.map
            .values()
            .filter(|(saved_pubkey, _)| saved_pubkey == pubkey)
            .count()
    }

    /// When the unaccepted offer queue has reached `global_unaccepted_limit`, deterministically
    /// select the oldest offer belonging to the peer holding the most unaccepted offers if the
    /// incoming peer holds strictly fewer offers (`incoming_count + 1 < max_count`).
    /// Does not mutate the queue so callers can verify admission before committing eviction.
    fn select_eviction_candidate(
        &self,
        incoming_peer: &Pubkey,
        global_unaccepted_limit: usize,
    ) -> Option<Hash256> {
        if self.map.len() < global_unaccepted_limit {
            return None;
        }
        let mut counts: HashMap<Pubkey, usize> = HashMap::new();
        for (peer, _) in self.map.values() {
            *counts.entry(*peer).or_insert(0) += 1;
        }
        let max_count = counts.values().copied().max()?;
        let incoming_count = counts.get(incoming_peer).copied().unwrap_or(0);
        if incoming_count.saturating_add(1) >= max_count {
            return None;
        }
        self.map
            .iter()
            .filter(|(_, (peer, _))| counts.get(peer).copied().unwrap_or(0) == max_count)
            .min_by_key(|(id, (_, entry))| (entry.created_at, **id))
            .map(|(id, _)| *id)
    }

    fn check_can_insert(
        &self,
        id: &Hash256,
        pubkey: &Pubkey,
        open_channel: &OpenChannelV2,
    ) -> ProcessingChannelResult {
        if let Some(existing_value) = self.map.get(id) {
            let err_message = format!(
                "A channel from {:?} of id {:?} is already awaiting to be accepted",
                pubkey, id,
            );
            warn!("{}: {:?}", err_message, existing_value);
            return Err(ProcessingChannelError::RepeatedProcessing(err_message));
        }

        // The map should be small because of the flow control, so calculate the total number and
        // bytes on the fly.
        let (total_number, total_bytes) = self
            .map
            .values()
            .filter(|(saved_pubkey, _)| saved_pubkey == pubkey)
            .fold(
                (1, open_channel.mem_size()),
                |(count, size), (_, saved_open_channel)| {
                    (count + 1, size + saved_open_channel.open_channel.mem_size())
                },
            );

        if total_number > self.total_number_limit {
            return Err(ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(
                format!("Total number exceeds the limit {}", self.total_number_limit),
            ));
        }
        if total_bytes > self.total_bytes_limit {
            return Err(ProcessingChannelError::ToBeAcceptedChannelsExceedLimit(
                format!("Total bytes exceeds the limit {}", self.total_bytes_limit),
            ));
        }

        Ok(())
    }

    // insert and apply throttle control
    fn try_insert(
        &mut self,
        id: Hash256,
        pubkey: Pubkey,
        open_channel: OpenChannelV2,
    ) -> ProcessingChannelResult {
        self.check_can_insert(&id, &pubkey, &open_channel)?;

        debug!(
            "Channel from {:?} of id {:?} is now awaiting to be accepted: {:?}",
            &pubkey, &id, &open_channel
        );
        self.map.insert(
            id,
            (
                pubkey,
                PendingOpenChannel {
                    open_channel,
                    created_at: now_timestamp_as_millis_u64(),
                },
            ),
        );
        Ok(())
    }
}

const JIT_RETRY_MIN_DELAY_MS: u64 = 50;
const JIT_RETRY_MAX_DELAY_MS: u64 = 5_000;

fn jit_retry_backoff(previous_delay_ms: Option<u64>) -> (u64, u64) {
    let current = previous_delay_ms
        .unwrap_or(JIT_RETRY_MIN_DELAY_MS)
        .clamp(JIT_RETRY_MIN_DELAY_MS, JIT_RETRY_MAX_DELAY_MS);
    let next = current
        .saturating_mul(2)
        .clamp(JIT_RETRY_MIN_DELAY_MS, JIT_RETRY_MAX_DELAY_MS);
    (current, next)
}

impl<S, C> FiberActorState<S, C>
where
    S: NetworkActorStateStore
        + ChannelActorStateStore
        + ChannelOpenRecordStore
        + NetworkGraphStateStore
        + GossipMessageStore
        + PreimageStore
        + InvoiceStore
        + Clone
        + Send
        + Sync
        + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    fn abort_pending_open(&mut self, peer: Pubkey, channel_id: Hash256, reason: &str) {
        self.store.delete_channel_open_record(&channel_id);
        self.to_be_accepted_channels.remove(&channel_id);
        self.orphaned_inbound_offers.remove(&channel_id);
        let abort = FiberMessageWithTarget::new(
            peer,
            FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxAbort(TxAbort {
                channel_id,
                message: reason.as_bytes().to_vec(),
            })),
        );
        self.network
            .send_message(FiberActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(abort),
            ))
            .expect(ASSUME_NETWORK_ACTOR_ALIVE);
        debug_event!(self.network, "ChannelAutoAcceptFailed");
    }
    fn probe_bucket_rate_limited(
        map: &mut HashMap<Pubkey, VecDeque<u64>>,
        upstream_peer: &Pubkey,
        now_ms: u64,
    ) -> bool {
        const TRAMPOLINE_PROBE_WINDOW_MS: u64 = 60_000;
        const MAX_TRAMPOLINE_PROBE_FAILURES: usize = 20;
        let Some(entries) = map.get_mut(upstream_peer) else {
            return false;
        };
        while entries
            .front()
            .is_some_and(|&ts| now_ms.saturating_sub(ts) > TRAMPOLINE_PROBE_WINDOW_MS)
        {
            entries.pop_front();
        }
        if entries.is_empty() {
            map.remove(upstream_peer);
            return false;
        }
        entries.len() >= MAX_TRAMPOLINE_PROBE_FAILURES
    }

    fn record_probe_bucket_failure(
        map: &mut HashMap<Pubkey, VecDeque<u64>>,
        upstream_peer: Pubkey,
        now_ms: u64,
    ) {
        const TRAMPOLINE_PROBE_WINDOW_MS: u64 = 60_000;
        const MAX_TRACKED_PROBE_PEERS: usize = 2_048;
        if !map.contains_key(&upstream_peer) && map.len() >= MAX_TRACKED_PROBE_PEERS {
            map.retain(|_, entries| {
                while entries
                    .front()
                    .is_some_and(|&ts| now_ms.saturating_sub(ts) > TRAMPOLINE_PROBE_WINDOW_MS)
                {
                    entries.pop_front();
                }
                !entries.is_empty()
            });
            if map.len() >= MAX_TRACKED_PROBE_PEERS {
                if let Some(evict) = map.keys().next().copied() {
                    map.remove(&evict);
                }
            }
        }
        let entries = map.entry(upstream_peer).or_default();
        while entries
            .front()
            .is_some_and(|&ts| now_ms.saturating_sub(ts) > TRAMPOLINE_PROBE_WINDOW_MS)
        {
            entries.pop_front();
        }
        entries.push_back(now_ms);
    }

    fn trampoline_probe_rate_limited(&mut self, upstream_peer: &Pubkey, now_ms: u64) -> bool {
        Self::probe_bucket_rate_limited(&mut self.trampoline_probe_failures, upstream_peer, now_ms)
    }

    fn record_trampoline_probe_failure(&mut self, upstream_peer: Pubkey, now_ms: u64) {
        Self::record_probe_bucket_failure(
            &mut self.trampoline_probe_failures,
            upstream_peer,
            now_ms,
        );
    }

    fn jit_rejection_probe_rate_limited(&mut self, upstream_peer: &Pubkey, now_ms: u64) -> bool {
        Self::probe_bucket_rate_limited(
            &mut self.jit_rejection_probe_failures,
            upstream_peer,
            now_ms,
        )
    }

    fn record_jit_rejection_probe_failure_for_peer(&mut self, upstream_peer: Pubkey, now_ms: u64) {
        Self::record_probe_bucket_failure(
            &mut self.jit_rejection_probe_failures,
            upstream_peer,
            now_ms,
        );
    }

    async fn retry_jit_waiting_payments(
        &mut self,
        myself: &FiberActorRef,
        channel_id: Hash256,
        peer: &Pubkey,
        outpoint: &OutPoint,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        let sponsor_finalized = self.jit.finalize_sponsored_open(&channel_id);
        if self.jit.open_id(peer) == Some(channel_id)
            && self.channel_funding_outpoint_is(channel_id, outpoint)
        {
            let Some(payment_hash) = self.jit.take_funded_payment(peer) else {
                if sponsor_finalized {
                    self.persist_jit();
                }
                return;
            };
            // Carve the receiver's refundable cell reserve and open fee out of the
            // initial forwarded TLC amount idempotently from `original_amount`.
            // The inner trampoline onion keeps the full invoice amount so the
            // receiver verifies `add_tlc.amount + jit_reserve_credit_remaining == final_amount`.
            if let Some(carve_out) = self.jit.carve_out_for_channel(&channel_id).cloned() {
                if carve_out.payment_hash == payment_hash {
                    let target_amount = carve_out
                        .original_amount
                        .saturating_sub(carve_out.open_fee_carve_out)
                        .saturating_sub(u128::from(carve_out.reserve_carve_out));
                    let local_balance = self
                        .store
                        .get_channel_actor_state(&channel_id)
                        .map(|ch| ch.get_local_balance());
                    if target_amount == 0
                        || target_amount < self.tlc_min_value
                        || local_balance.is_some_and(|bal| bal < target_amount)
                    {
                        warn!(
                            channel_id = ?channel_id,
                            payment_hash = ?payment_hash,
                            target_amount,
                            tlc_min_value = self.tlc_min_value,
                            local_balance = ?local_balance,
                            "Ready JIT channel cannot cover carved-out payment; failing promptly"
                        );
                        self.fail_jit_payment(
                            payment_hash,
                            "JIT channel balance is below carved-out payment amount",
                        )
                        .await;
                        self.drain_jit_pumps(myself, network_graph).await;
                        return;
                    }
                    if let Some(mut session) = self.store.get_payment_session(payment_hash) {
                        if session.request.amount != target_amount {
                            session.request.amount = target_amount;
                            self.store.insert_payment_session(session);
                        }
                    }
                }
            } else if let Some(pb) = self.store.get_pre_broadcast_jit(&channel_id) {
                if pb.payment_hash == payment_hash && !pb.broadcast_authorized {
                    if let Some(mut session) = self.store.get_payment_session(payment_hash) {
                        let original_amount = session.request.amount;
                        let target_amount = original_amount
                            .saturating_sub(pb.open_fee_carve_out)
                            .saturating_sub(u128::from(pb.reserve_ckb));
                        let local_balance = self
                            .store
                            .get_channel_actor_state(&channel_id)
                            .map(|ch| ch.get_local_balance());
                        if target_amount == 0
                            || target_amount < self.tlc_min_value
                            || local_balance.is_some_and(|bal| bal < target_amount)
                        {
                            warn!(
                                channel_id = ?channel_id,
                                payment_hash = ?payment_hash,
                                target_amount,
                                tlc_min_value = self.tlc_min_value,
                                local_balance = ?local_balance,
                                "Ready JIT channel cannot cover carved-out payment; failing promptly"
                            );
                            self.fail_jit_payment(
                                payment_hash,
                                "JIT channel balance is below carved-out payment amount",
                            )
                            .await;
                            self.drain_jit_pumps(myself, network_graph).await;
                            return;
                        }
                        session.request.amount = target_amount;
                        self.store.insert_payment_session(session);
                        self.jit.record_carve_out(PersistedJitCarveOut {
                            channel_id,
                            payment_hash,
                            original_amount,
                            open_fee_carve_out: pb.open_fee_carve_out,
                            reserve_carve_out: pb.reserve_ckb,
                        });
                    }
                }
            }
            self.jit.reserve_channel(*peer, channel_id, payment_hash);
            self.dispatch_ready_jit_payment(myself, *peer, payment_hash, network_graph)
                .await;
            return;
        }

        if let Some(restored_id) = self
            .jit
            .restored_forward_channels(peer)
            .into_iter()
            .find(|id| self.channel_funding_outpoint_is(*id, outpoint))
        {
            if let Some(payment_hash) = self.jit.take_restored_forward(restored_id) {
                self.dispatch_ready_jit_payment(myself, *peer, payment_hash, network_graph)
                    .await;
                return;
            }
        }
        if sponsor_finalized {
            self.persist_jit();
        }
        if self.jit.front_queued(peer).is_some() {
            self.jit.schedule_pump(*peer);
            self.drain_jit_pumps(myself, network_graph).await;
        }
    }

    fn channel_funding_outpoint_is(&self, channel_id: Hash256, outpoint: &OutPoint) -> bool {
        self.store
            .get_channel_actor_state(&channel_id)
            .and_then(|channel| channel.get_funding_transaction_outpoint())
            .is_some_and(|known| &known == outpoint)
    }

    async fn dispatch_ready_jit_payment(
        &mut self,
        myself: &FiberActorRef,
        peer: Pubkey,
        payment_hash: Hash256,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        // Pathfinding reads the stored reservation, so write it before the retry runs.
        self.persist_jit();
        if !self.jit_upstream_still_held(payment_hash) {
            self.fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                .await;
            self.drain_jit_pumps(myself, network_graph).await;
            return;
        }
        if let Err(err) = myself.send_message(FiberActorMessage::new_event(
            FiberActorEvent::RetrySendPayment(PaymentSessionKey::from(payment_hash), None),
        )) {
            debug!(
                "Failed to retry JIT payment {:?} after channel ready: {:?}",
                payment_hash, err
            );
            self.finish_jit_payment(payment_hash).await;
            self.drain_jit_pumps(myself, network_graph).await;
            return;
        }
        self.jit.schedule_pump(peer);
        self.drain_jit_pumps(myself, network_graph).await;
        self.persist_jit();
    }

    async fn resume_waiting_jit_payments(
        &mut self,
        myself: &FiberActorRef,
        peer: Pubkey,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        self.jit.schedule_pump(peer);
        self.drain_jit_pumps(myself, network_graph).await;
    }

    fn replace_jit_open_channel_id(
        &mut self,
        old: Hash256,
        new: Hash256,
        remote_reserved_ckb_amount: u64,
    ) {
        self.jit.replace_open_id(old, new);
        if let Some(mut pb) = self.store.get_pre_broadcast_jit(&old) {
            self.store.delete_pre_broadcast_jit(&old);
            pb.channel_id = new;
            pb.reserve_ckb = pb.reserve_ckb.min(remote_reserved_ckb_amount);
            self.store.insert_pre_broadcast_jit(pb.clone());
            self.jit.update_pre_broadcast_reserve(&new, pb.reserve_ckb);
            self.jit.update_carve_out_reserve(&new, pb.reserve_ckb);
        } else if let Some(mut pb) = self.store.get_pre_broadcast_jit(&new) {
            let clamped = pb.reserve_ckb.min(remote_reserved_ckb_amount);
            if clamped != pb.reserve_ckb {
                pb.reserve_ckb = clamped;
                self.store.insert_pre_broadcast_jit(pb);
            }
            self.jit.update_pre_broadcast_reserve(&new, clamped);
            self.jit.update_carve_out_reserve(&new, clamped);
        } else if self.jit.is_pre_broadcast_channel(&new) {
            self.jit
                .update_pre_broadcast_reserve(&new, remote_reserved_ckb_amount);
            self.jit
                .update_carve_out_reserve(&new, remote_reserved_ckb_amount);
        }
        self.persist_jit();
    }

    fn persist_jit(&self) {
        let snapshot = self.jit.snapshot();
        let saved = self.store.get_jit_tracking();
        let unchanged = match &saved {
            Some(saved) => saved == &snapshot,
            None => snapshot == Default::default(),
        };
        if !unchanged {
            self.store.insert_jit_tracking(snapshot);
        }
    }

    fn restore_persisted_jit(&mut self) {
        let Some(saved) = self.store.get_jit_tracking() else {
            return;
        };
        for open in saved.opens {
            if !self.jit_upstream_still_held(open.payment_hash) {
                continue;
            }
            self.restore_jit_channel(open.peer, open.channel_id, open.payment_hash, true);
        }
        for queue in saved.queued {
            for payment_hash in queue.payments {
                if self.jit_upstream_still_held(payment_hash) {
                    self.jit.enqueue(queue.peer, payment_hash);
                }
            }
        }
        for reservation in saved.reserved {
            if !self.jit_upstream_still_held(reservation.payment_hash) {
                continue;
            }
            self.restore_jit_channel(
                reservation.peer,
                reservation.channel_id,
                reservation.payment_hash,
                false,
            );
        }
        for carve_out in saved.carve_outs {
            if self.jit_upstream_still_held(carve_out.payment_hash) {
                self.jit.record_carve_out(carve_out);
            }
        }
        for peer in self.jit.queued_peers() {
            self.jit.schedule_pump(peer);
        }
        self.persist_jit();
    }

    fn upstream_peers_for_session(&self, session: &PaymentSession) -> Vec<Pubkey> {
        let mut peers = Vec::new();
        if let Some(context) = session.request.trampoline_context.as_ref() {
            for prev in &context.previous_tlcs {
                if let Some(peer) = self
                    .peer_channel_index
                    .get_peer_by_channel_id(&prev.prev_channel_id)
                {
                    if !peers.contains(&peer) {
                        peers.push(peer);
                    }
                }
            }
        }
        peers
    }

    fn session_has_active_forward(&self, session: &PaymentSession) -> bool {
        session.has_outstanding_channel_work(&self.store)
            || (!session.status.is_final()
                && session
                    .attempts()
                    .any(|attempt| !attempt.status.is_final() && !attempt.is_retrying()))
    }

    fn schedule_offline_hold_timer(
        &mut self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
        delay_ms: u64,
    ) {
        self.abort_offline_hold_timer(&payment_hash);
        let handle = myself.send_after(Duration::from_millis(delay_ms), move || {
            FiberActorMessage::new_command(FiberActorCommand::JitOfflineHoldTimeout(payment_hash))
        });
        self.jit_offline_hold_timers.insert(payment_hash, handle);
    }

    fn abort_offline_hold_timer(&mut self, payment_hash: &Hash256) {
        if let Some(handle) = self.jit_offline_hold_timers.remove(payment_hash) {
            handle.abort();
        }
    }

    fn clear_offline_hold(&mut self, payment_hash: &Hash256) {
        self.abort_offline_hold_timer(payment_hash);
        let removed = self.jit.remove_offline_hold(payment_hash).is_some();
        if removed {
            self.store.delete_jit_offline_hold(payment_hash);
        }
    }

    fn restore_persisted_jit_offline_state(&mut self, myself: &FiberActorRef) {
        let now_ms = now_timestamp_as_millis_u64();
        for record in self.store.iter_jit_registrations() {
            if record.expires_at_ms <= now_ms {
                self.store.delete_jit_registration(&record.peer);
            } else if self.jit.config().offline_hold_enabled() {
                let peer = record.peer;
                let has_channel_history = !self.store.get_channel_ids_by_pubkey(&peer).is_empty();
                if !self
                    .jit
                    .restore_persisted_registration(record, has_channel_history, now_ms)
                {
                    self.store.delete_jit_registration(&peer);
                }
            }
        }
        for hold in self.store.iter_jit_offline_holds() {
            let payment_hash = hold.payment_hash;
            if !self.jit_upstream_still_held(payment_hash) || self.jit.tracks_payment(payment_hash)
            {
                self.store.delete_jit_offline_hold(&payment_hash);
                continue;
            }
            let upstream_peers = self
                .store
                .get_payment_session(payment_hash)
                .map(|s| self.upstream_peers_for_session(&s))
                .unwrap_or_default();
            if !self.jit.config().offline_hold_enabled() || hold.deadline_ms <= now_ms {
                let mut expired = hold;
                expired.deadline_ms = 0;
                self.jit.restore_offline_hold(expired, upstream_peers);
                let _ = myself.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::JitOfflineHoldTimeout(payment_hash),
                ));
                continue;
            }
            let delay_ms = hold.deadline_ms.saturating_sub(now_ms);
            self.jit.restore_offline_hold(hold, upstream_peers);
            self.schedule_offline_hold_timer(myself, payment_hash, delay_ms);
        }
    }

    async fn park_offline_jit_payment(
        &mut self,
        myself: &FiberActorRef,
        hold: PersistedJitOfflineHold,
        upstream_peers: Vec<Pubkey>,
    ) -> Result<bool, &'static str> {
        let payment_hash = hold.payment_hash;
        let target = hold.peer;
        let deadline_ms = hold.deadline_ms;
        let needs_jit_open = hold.needs_jit_open;
        let delay_ms = deadline_ms.saturating_sub(hold.held_at_ms);
        let inserted = self
            .jit
            .hold_offline_payment(hold.clone(), upstream_peers)?;
        if inserted {
            self.store.insert_jit_offline_hold(hold);
            // Monotonic hand-off: durably persist the offline hold BEFORE removing
            // from PersistedJit.queued so a crash never drops the payment.
            if self.jit.front_queued(&target).is_some() {
                self.jit.release_queued(&target, payment_hash);
                self.persist_jit();
                if self.jit.front_queued(&target).is_some() {
                    self.jit.schedule_pump(target);
                }
            }
            self.schedule_offline_hold_timer(myself, payment_hash, delay_ms);
            info!(
                peer = ?target,
                payment_hash = ?payment_hash,
                deadline_ms,
                needs_jit_open,
                "Held incoming payment for offline JIT peer"
            );
            debug_event!(self.network, "JitOfflinePaymentHeld");
        }
        Ok(inserted)
    }

    async fn wake_offline_jit_holds_for_asset(
        &mut self,
        myself: &FiberActorRef,
        peer: Pubkey,
        registered_asset: &Option<Script>,
    ) {
        let holds = self.jit.offline_holds_for_peer(&peer);
        if holds.is_empty() {
            return;
        }
        let now_ms = now_timestamp_as_millis_u64();
        let mut promoted = Vec::new();
        let mut persisted_changed = false;
        for hold in holds {
            let Some(session) = self.store.get_payment_session(hold.payment_hash) else {
                self.clear_offline_hold(&hold.payment_hash);
                continue;
            };
            if session.status.is_final() {
                self.clear_offline_hold(&hold.payment_hash);
                continue;
            }
            if &session.request.udt_type_script != registered_asset {
                continue;
            }
            if self.jit.is_offline_hold_waking(&hold.payment_hash)
                || self.session_has_active_forward(&session)
            {
                continue;
            }
            if !hold.needs_jit_open
                && self.peer_has_asset_channel(
                    &peer,
                    session.request.amount,
                    hold.payment_hash,
                    registered_asset,
                )
            {
                // Existing channel is present; let wake_existing_channel_waits dispatch it.
                continue;
            }
            if now_ms >= hold.deadline_ms {
                self.clear_offline_hold(&hold.payment_hash);
                debug_event!(self.network, "JitOfflinePaymentTimedOut");
                self.fail_jit_payment(
                    hold.payment_hash,
                    "offline JIT receiver did not reconnect before hold deadline",
                )
                .await;
                continue;
            }
            if !self.jit_upstream_still_held(hold.payment_hash) {
                self.clear_offline_hold(&hold.payment_hash);
                self.fail_jit_payment(hold.payment_hash, "upstream TLC is no longer held")
                    .await;
                continue;
            }
            if !self.jit.enqueue(peer, hold.payment_hash) {
                self.clear_offline_hold(&hold.payment_hash);
                self.fail_jit_payment(hold.payment_hash, "JIT payment queue limit reached")
                    .await;
                continue;
            }
            promoted.push(hold.payment_hash);
            persisted_changed = true;
            self.jit.schedule_pump(peer);
            let _ = myself;
        }
        // Monotonic hand-off: durably persist PersistedJit.queued BEFORE deleting
        // JIT_OFFLINE_HOLD_PREFIX so a crash never leaves a payment in neither table.
        if persisted_changed {
            self.persist_jit();
            for payment_hash in promoted {
                self.clear_offline_hold(&payment_hash);
            }
        }
    }

    async fn handle_jit_offline_hold_timeout(
        &mut self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        self.jit_offline_hold_timers.remove(&payment_hash);
        let Some(hold) = self.jit.offline_hold(&payment_hash).cloned() else {
            return;
        };
        let now_ms = now_timestamp_as_millis_u64();
        if now_ms < hold.deadline_ms {
            let delay_ms = hold.deadline_ms.saturating_sub(now_ms);
            self.schedule_offline_hold_timer(myself, payment_hash, delay_ms);
            return;
        }
        let Some(session) = self.store.get_payment_session(payment_hash) else {
            self.clear_offline_hold(&payment_hash);
            return;
        };
        if session.status.is_final() || self.session_has_active_forward(&session) {
            self.clear_offline_hold(&payment_hash);
            return;
        }
        if self.jit.is_offline_hold_waking(&payment_hash)
            && self
                .inflight_payments
                .contains_key(&PaymentSessionKey::from(payment_hash))
        {
            // Defer instead of racing an active PaymentActor that is building a route / creating
            // an attempt for this woken hold.
            self.schedule_offline_hold_timer(myself, payment_hash, 500);
            return;
        }
        self.clear_offline_hold(&payment_hash);
        debug_event!(self.network, "JitOfflinePaymentTimedOut");
        self.fail_jit_payment(
            payment_hash,
            "offline JIT receiver did not reconnect before hold deadline",
        )
        .await;
        self.drain_jit_pumps(myself, network_graph).await;
    }

    fn restore_jit_channel(
        &mut self,
        peer: Pubkey,
        channel_id: Hash256,
        payment_hash: Hash256,
        from_open: bool,
    ) {
        let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
            self.jit.enqueue(peer, payment_hash);
            return;
        };
        match channel.state {
            ChannelState::ChannelReady => {
                self.jit
                    .restore_ready_channel(peer, channel_id, payment_hash, from_open);
            }
            ChannelState::Stale | ChannelState::ShuttingDown(_) | ChannelState::Closed(_) => {
                self.jit.enqueue(peer, payment_hash);
            }
            _ if from_open => {
                self.jit.record_open(peer, channel_id, payment_hash);
            }
            _ => {
                if self.jit.open_id(&peer).is_none() {
                    self.jit.record_open(peer, channel_id, payment_hash);
                }
                self.jit.reserve_channel(peer, channel_id, payment_hash);
            }
        }
    }

    async fn publish_ready_channels_to_graph(
        &self,
        peer: &Pubkey,
        udt_type_script: &Option<Script>,
        network_graph: &Arc<RwLock<NetworkGraph<S>>>,
    ) {
        let mut graph = network_graph.write().await;
        for channel_id in self
            .peer_channel_index
            .get_channels(peer)
            .into_iter()
            .flatten()
        {
            let Some(state) = self.store.get_channel_actor_state(&channel_id) else {
                continue;
            };
            if state.state != ChannelState::ChannelReady
                || &state.funding_udt_type_script != udt_type_script
            {
                continue;
            }
            if let Ok(info) = ChannelInfo::try_from(&state) {
                graph.process_owned_channel_update_event(OwnedChannelUpdateEvent::Up(info));
            }
        }
    }

    fn peer_asset_channel_can_forward(
        &self,
        peer: &Pubkey,
        amount: u128,
        payment_hash: Hash256,
        udt_type_script: &Option<Script>,
    ) -> bool {
        self.peer_asset_channels(peer, amount, payment_hash, udt_type_script)
            .into_iter()
            .any(|(_, routable)| routable)
    }

    fn peer_has_asset_channel(
        &self,
        peer: &Pubkey,
        amount: u128,
        payment_hash: Hash256,
        udt_type_script: &Option<Script>,
    ) -> bool {
        self.peer_asset_channels(peer, amount, payment_hash, udt_type_script)
            .into_iter()
            .any(|(candidate, _)| candidate)
    }

    /// `(ready with enough balance, routable after reestablishment)`.
    ///
    /// `udt_type_script` empty selects CKB channels. A set script selects that UDT only.
    /// A quarantined `Stale` channel cannot forward, so it is not an existing
    /// channel to wait on. Waiting on it holds the payment until the upstream
    /// TLC expires.
    fn peer_asset_channels(
        &self,
        peer: &Pubkey,
        amount: u128,
        payment_hash: Hash256,
        udt_type_script: &Option<Script>,
    ) -> Vec<(bool, bool)> {
        self.peer_channel_index
            .get_channels(peer)
            .into_iter()
            .flatten()
            .filter_map(|channel_id| {
                if !self
                    .jit
                    .allows_channel_for_payment(channel_id, payment_hash)
                {
                    return None;
                }
                if self
                    .store
                    .get_pre_broadcast_jit(&channel_id)
                    .is_some_and(|pb| pb.payment_hash != payment_hash)
                {
                    return None;
                }
                if self
                    .store
                    .get_jit_reserve_credit(&channel_id)
                    .is_some_and(|credit| credit.awaiting_funding_confirmation)
                {
                    return None;
                }
                let channel = self.store.get_channel_actor_state(&channel_id)?;
                if &channel.funding_udt_type_script != udt_type_script {
                    return None;
                }
                let Ok(offered) = channel.get_offered_tlc_balance() else {
                    return None;
                };
                if channel.get_local_balance().saturating_sub(offered) < amount {
                    return None;
                }
                if !Self::channel_can_forward_jit_amount(&channel, amount) {
                    return None;
                }
                let candidate = channel.state == ChannelState::ChannelReady;
                let routable = channel.state == ChannelState::ChannelReady
                    && channel.connectivity_state == ChannelConnectivityState::Online
                    && !channel.reestablishing
                    && self.is_channel_online(&channel_id)
                    && channel
                        .get_funding_transaction_outpoint()
                        .is_some_and(|outpoint| self.outpoint_channel_map.contains_key(&outpoint));
                Some((candidate, routable))
            })
            .collect()
    }

    fn channel_can_forward_jit_amount(channel: &ChannelActorState, amount: u128) -> bool {
        channel.can_be_tlc_sender()
            && channel.local_tlc_info.enabled
            && (channel.local_tlc_info.tlc_minimum_value == 0
                || amount >= channel.local_tlc_info.tlc_minimum_value)
    }

    /// A JIT payment that must not be forwarded once its incoming TLC is gone.
    ///
    /// Reservations are included. A ready channel is no longer "waiting", but the
    /// payment is still bound to the upstream TLC until it is forwarded or failed.
    fn jit_payment_depends_on_upstream(&self, payment_hash: Hash256) -> bool {
        self.jit.tracks_payment(payment_hash)
            || self.jit.is_direct_retry(payment_hash)
            || self.jit.is_waiting_for_existing_channel(payment_hash)
    }

    fn jit_downstream_is_routable(&self, peer: &Pubkey, payment_hash: Hash256) -> bool {
        let Some(session) = self.store.get_payment_session(payment_hash) else {
            return false;
        };
        let amount = session.request.amount;
        let udt_type_script = session.request.udt_type_script.clone();
        self.peer_channel_index
            .get_channels(peer)
            .into_iter()
            .flatten()
            .any(|channel_id| {
                if !self
                    .jit
                    .allows_channel_for_payment(channel_id, payment_hash)
                {
                    return false;
                }
                let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
                    return false;
                };
                if !Self::channel_can_forward_jit_amount(&channel, amount) {
                    return false;
                }
                channel.state == ChannelState::ChannelReady
                    && channel.funding_udt_type_script == udt_type_script
                    && channel.connectivity_state == ChannelConnectivityState::Online
                    && !channel.reestablishing
                    && self.is_channel_online(&channel_id)
                    && channel
                        .get_funding_transaction_outpoint()
                        .is_some_and(|outpoint| self.outpoint_channel_map.contains_key(&outpoint))
            })
    }

    fn jit_retry_should_wait(&mut self, payment_hash: Hash256) -> bool {
        let mut released_dead_reservation = false;
        for channel_id in self.jit.reserved_channels_for_payment(payment_hash) {
            let dead = self
                .store
                .get_channel_actor_state(&channel_id)
                .is_none_or(|ch| {
                    matches!(
                        ch.state,
                        ChannelState::Stale
                            | ChannelState::ShuttingDown(_)
                            | ChannelState::Closed(_)
                    )
                });
            if dead && self.jit.release_reserved_channel(&channel_id).is_some() {
                released_dead_reservation = true;
            }
        }
        if released_dead_reservation {
            self.persist_jit();
        }
        let waiting_existing = self.jit.is_waiting_for_existing_channel(payment_hash);
        let tracks_payment = self.jit.tracks_payment(payment_hash);
        let tracked = tracks_payment || self.jit.is_direct_retry(payment_hash) || waiting_existing;
        if !tracked {
            return false;
        }
        let Some(peer) = self.jit.peer_for_payment(payment_hash) else {
            return false;
        };
        let Some(session) = self.store.get_payment_session(payment_hash) else {
            return false;
        };
        if waiting_existing
            && !tracks_payment
            && !self.peer_has_asset_channel(
                &peer,
                session.request.amount,
                payment_hash,
                &session.request.udt_type_script,
            )
        {
            self.jit.clear_existing_channel_wait(payment_hash);
            return false;
        }
        if !self.jit_downstream_is_routable(&peer, payment_hash) {
            return true;
        }
        !self.peer_asset_channel_can_forward(
            &peer,
            session.request.amount,
            payment_hash,
            &session.request.udt_type_script,
        )
    }

    fn jit_upstream_still_held(&self, payment_hash: Hash256) -> bool {
        let Some(session) = self.store.get_payment_session(payment_hash) else {
            return false;
        };
        if session.status.is_final() {
            return false;
        }
        let Some(context) = session.request.trampoline_context.as_ref() else {
            return false;
        };
        context.previous_tlcs.iter().any(|prev| {
            self.store
                .get_channel_actor_state(&prev.prev_channel_id)
                .is_some_and(|channel| {
                    buffered_trampoline_upstream_status(&channel, payment_hash, prev.prev_tlc_id)
                        == BufferedTrampolineUpstreamStatus::Pending
                })
        })
    }

    fn restore_carve_out_amount_if_non_final(&self, channel_id: &Hash256) {
        let Some(carve_out) = self.jit.carve_out_for_channel(channel_id) else {
            return;
        };
        if let Some(mut session) = self.store.get_payment_session(carve_out.payment_hash) {
            if !session.status.is_final() && session.request.amount != carve_out.original_amount {
                session.request.amount = carve_out.original_amount;
                self.store.insert_payment_session(session);
            }
        }
    }

    async fn finish_jit_payment(&mut self, payment_hash: Hash256) {
        // Every finished payment reaches here. The store snapshot only changes
        // when this payment held an open, a queue entry, or a reservation.
        let persisted = self.jit.tracks_payment(payment_hash);
        self.clear_offline_hold(&payment_hash);
        self.jit_retry_delay_ms.remove(&payment_hash);
        self.jit_retry_armed.remove(&payment_hash);
        self.jit.forget_direct_retry(payment_hash);
        self.jit.release_reservation(payment_hash);
        self.jit.remove_carve_outs_for_payment(payment_hash);
        let (peer, ip_bucket, abandon) = self.jit.detach_with_bucket(payment_hash);
        self.abandon_idle_jit_opens(peer.map(|peer| (peer, ip_bucket, payment_hash)), abandon)
            .await;
        if let Some(peer) = peer {
            self.jit.schedule_pump(peer);
        }
        if persisted {
            self.persist_jit();
        }
    }

    async fn abandon_idle_jit_opens(
        &mut self,
        restore_to: Option<(Pubkey, IpBucket, Hash256)>,
        channel_ids: Vec<Hash256>,
    ) {
        let mut restore = Vec::new();
        for channel_id in channel_ids {
            if channel_id == Hash256::default() {
                continue;
            }
            let still_funding =
                self.store
                    .get_channel_actor_state(&channel_id)
                    .is_some_and(|channel| {
                        !matches!(
                            channel.state,
                            ChannelState::ChannelReady
                                | ChannelState::Stale
                                | ChannelState::ShuttingDown(_)
                                | ChannelState::Closed(_)
                        )
                    });
            match self.abandon_channel(channel_id).await {
                Ok(()) => {
                    self.jit.refund_sponsored_open(&channel_id);
                    self.restore_carve_out_amount_if_non_final(&channel_id);
                    self.jit.remove_carve_out(&channel_id);
                    self.jit.remove_pre_broadcast(&channel_id);
                    self.store.delete_pre_broadcast_jit(&channel_id);
                }
                Err(err) if !still_funding => {
                    debug!("JIT channel {channel_id:?} is no longer an inflight open: {err}");
                }
                Err(err) => {
                    debug!(
                        "JIT channel {channel_id:?} stayed open after its payment was dropped: {err}"
                    );
                    restore.push(channel_id);
                }
            }
        }
        if let Some((peer, ip_bucket, payment_hash)) = restore_to {
            for channel_id in restore {
                self.jit
                    .record_open_with_bucket(peer, channel_id, payment_hash, ip_bucket);
            }
        }
    }

    async fn fail_jit_payment(&mut self, payment_hash: Hash256, reason: &str) {
        Box::pin(self.fail_jit_payment_with_code(
            payment_hash,
            reason,
            TlcErrorCode::TemporaryNodeFailure,
        ))
        .await;
    }

    async fn fail_jit_payment_with_code(
        &mut self,
        payment_hash: Hash256,
        reason: &str,
        code: TlcErrorCode,
    ) {
        Box::pin(self.fail_jit_payment_inner(payment_hash, reason, code, true)).await;
    }

    async fn fail_jit_payment_inner(
        &mut self,
        payment_hash: Hash256,
        reason: &str,
        code: TlcErrorCode,
        persist: bool,
    ) {
        match self
            .abort_unbroadcast_pre_broadcast_jits_for_payment(payment_hash)
            .await
        {
            PreBroadcastAbortOutcome::Aborted => {}
            PreBroadcastAbortOutcome::Authorized => {
                warn!(
                    payment_hash = ?payment_hash,
                    "Refusing to fail JIT payment because a pre-broadcast channel is already authorized or broadcasting"
                );
                return;
            }
            PreBroadcastAbortOutcome::RetryLater => {
                warn!(
                    payment_hash = ?payment_hash,
                    "Deferring JIT payment failure while retrying unconfirmed pre-broadcast channel abandonment"
                );
                return;
            }
        }
        self.clear_offline_hold(&payment_hash);
        self.jit_retry_delay_ms.remove(&payment_hash);
        self.jit_retry_armed.remove(&payment_hash);
        self.jit.forget_direct_retry(payment_hash);
        let (peer, ip_bucket, opens_to_abandon) = self.jit.detach_with_bucket(payment_hash);
        if let Some(mut session) = self.store.get_payment_session(payment_hash) {
            if !session.status.is_final() {
                session.set_failed_status(reason);
                session.last_error_code = Some(code);
                self.store.insert_payment_session(session);
                if let Some(actor) = self
                    .inflight_payments
                    .get(&PaymentSessionKey::from(payment_hash))
                {
                    let _ = actor.send_message(PaymentActorMessage::RetrySendPayment(None));
                }
                Box::pin(self.resolve_trampoline_upstream(
                    self.network.clone(),
                    payment_hash.into(),
                    None,
                ))
                .await;
            }
        }
        Box::pin(self.abandon_idle_jit_opens(
            peer.map(|peer| (peer, ip_bucket, payment_hash)),
            opens_to_abandon,
        ))
        .await;
        if let Some(peer) = peer {
            self.jit.schedule_pump(peer);
        }
        self.jit.release_reservation(payment_hash);
        if persist {
            self.persist_jit();
        }
    }

    async fn fail_jit_open_if_needed(&mut self, channel_id: Hash256, reason: &StopReason) {
        let funding_unconfirmed = self
            .store
            .get_channel_actor_state(&channel_id)
            .is_none_or(|channel| channel.funding_tx_confirmed_at.is_none());
        let pre_sig_abort =
            (*reason == StopReason::Abandon || reason.is_abort_funding()) && funding_unconfirmed;
        let sponsor_changed = if self.jit.has_sponsored_channel(&channel_id) {
            if self.jit_open_can_abandon(channel_id) || pre_sig_abort {
                self.jit.refund_sponsored_open(&channel_id)
            } else {
                self.jit.finalize_sponsored_open(&channel_id)
            }
        } else {
            false
        };
        let pre_broadcast_fallback = if *reason == StopReason::Abandon {
            self.store
                .get_pre_broadcast_jit(&channel_id)
                .filter(|r| !r.broadcast_authorized && !r.broadcast_started)
                .map(|r| {
                    let bucket = self
                        .jit
                        .pre_broadcast_ip_bucket(&channel_id)
                        .unwrap_or_else(|| {
                            IpBucket::from_opt(self.p2p_peer_ips.get(&r.peer).copied())
                        });
                    (r.peer, bucket, r.payment_hash)
                })
        } else {
            None
        };
        if pre_sig_abort
            || self
                .store
                .get_pre_broadcast_jit(&channel_id)
                .is_none_or(|r| !r.broadcast_authorized && !r.broadcast_started)
        {
            self.restore_carve_out_amount_if_non_final(&channel_id);
            self.jit.remove_carve_out(&channel_id);
            self.jit.remove_pre_broadcast(&channel_id);
            self.store.delete_pre_broadcast_jit(&channel_id);
        }
        let reserved_owner = self.jit.release_reserved_channel(&channel_id);
        let Some((peer, bucket, payment_hash)) = self.jit.take_failed_open(channel_id) else {
            if let Some((peer, bucket, payment_hash)) = pre_broadcast_fallback {
                let abort = FiberMessageWithTarget::new(
                    peer,
                    FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxAbort(TxAbort {
                        channel_id,
                        message: b"JIT channel open abandoned".to_vec(),
                    })),
                );
                let _ = self.network.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::SendFiberMessage(abort),
                ));
                self.jit.record_open_failure_for_bucket(
                    peer,
                    bucket,
                    now_timestamp_as_millis_u64(),
                );
                self.jit.release_reservation(payment_hash);
                self.fail_jit_payment(payment_hash, "JIT channel open failed")
                    .await;
            } else if let Some((peer, payment_hash)) = reserved_owner {
                let should_fail = self
                    .store
                    .get_payment_session(payment_hash)
                    .is_some_and(|s| !s.status.is_final() && !self.session_has_active_forward(&s));
                self.persist_jit();
                if should_fail {
                    self.jit.schedule_pump(peer);
                    self.fail_jit_payment(payment_hash, "reserved JIT channel stopped")
                        .await;
                }
            } else if sponsor_changed {
                self.persist_jit();
            }
            return;
        };
        if reserved_owner.is_some() {
            self.persist_jit();
        }
        let bucket = if bucket == IpBucket::Unknown {
            IpBucket::from_opt(self.p2p_peer_ips.get(&peer).copied())
        } else {
            bucket
        };
        self.jit
            .record_open_failure_for_bucket(peer, bucket, now_timestamp_as_millis_u64());
        self.fail_jit_payment(payment_hash, "JIT channel open failed")
            .await;
    }

    fn peer_will_be_sponsored_for_reserve(&self, peer: &Pubkey, reserve_ckb: u64) -> bool {
        let has_history = !self.store.get_channel_ids_by_pubkey(peer).is_empty();
        self.jit
            .peer_eligible_for_sponsor(peer, reserve_ckb, has_history)
    }

    async fn maybe_open_jit_channel(
        &mut self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
        target: Pubkey,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        if let Some((open_channel, pre_broadcast_reserve_ckb, open_fee_carve_out)) = Box::pin(
            self.start_jit_channel_for_payment(myself, payment_hash, target, network_graph.clone()),
        )
        .await
        {
            let _ = myself.send_message(FiberActorMessage::new_command(
                FiberActorCommand::OpenPlannedJitChannel(
                    payment_hash,
                    Box::new(open_channel),
                    pre_broadcast_reserve_ckb,
                    open_fee_carve_out,
                ),
            ));
        }
        self.drain_jit_pumps(myself, network_graph).await;
    }

    async fn drain_jit_pumps(
        &mut self,
        myself: &FiberActorRef,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        if !self.jit.try_begin_drain() {
            return;
        }
        let mut blocked = Vec::new();
        while let Some(peer) = self.jit.pop_pump() {
            if self.jit.has_open(&peer)
                || self.peer_channel_index.opening_channel_count_by_peer(&peer) > 0
            {
                blocked.push(peer);
                continue;
            }
            let Some(payment_hash) = self.jit.front_queued(&peer) else {
                continue;
            };
            if let Some((open_channel, pre_broadcast_reserve_ckb, open_fee_carve_out)) =
                Box::pin(self.start_jit_channel_for_payment(
                    myself,
                    payment_hash,
                    peer,
                    network_graph.clone(),
                ))
                .await
            {
                let _ = myself.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::OpenPlannedJitChannel(
                        payment_hash,
                        Box::new(open_channel),
                        pre_broadcast_reserve_ckb,
                        open_fee_carve_out,
                    ),
                ));
            }
        }
        for peer in blocked {
            self.jit.schedule_pump(peer);
        }
        self.jit.end_drain();
    }

    async fn start_jit_channel_for_payment(
        &mut self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
        target: Pubkey,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) -> Option<(OpenChannelCommand, Option<u64>, u128)> {
        let Some(session) = self.store.get_payment_session(payment_hash) else {
            self.finish_jit_payment(payment_hash).await;
            return None;
        };
        if session.status.is_final() {
            self.jit.forget_direct_retry(payment_hash);
            self.finish_jit_payment(payment_hash).await;
            return None;
        }
        if self.session_has_active_forward(&session) {
            return None;
        }
        if session.request.allow_mpp || session.request.max_parts.is_some_and(|parts| parts > 1) {
            self.fail_jit_payment(
                payment_hash,
                "JIT channels do not support multi-part payments",
            )
            .await;
            return None;
        }
        if !self.jit_upstream_still_held(payment_hash) {
            self.fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                .await;
            return None;
        }
        let amount = session.request.amount;
        let asset = session.request.udt_type_script.clone();
        let has_asset_channel = self.peer_has_asset_channel(&target, amount, payment_hash, &asset);
        let channel_can_forward =
            self.peer_asset_channel_can_forward(&target, amount, payment_hash, &asset);
        let now_ms = now_timestamp_as_millis_u64();
        let upstream_peers = self.upstream_peers_for_session(&session);
        let peer_ready = self.jit.service_enabled()
            && self.jit.serves_asset(&target, &asset)
            && self.is_peer_available(&target)
            && self
                .p2p_peer_features
                .get(&target)
                .is_some_and(|features| features.supports_jit_channel());
        if let Some(hold) = self.jit.offline_hold(&payment_hash).cloned() {
            if now_ms >= hold.deadline_ms {
                self.clear_offline_hold(&payment_hash);
                debug_event!(self.network, "JitOfflinePaymentTimedOut");
                self.fail_jit_payment(
                    payment_hash,
                    "offline JIT receiver did not reconnect before hold deadline",
                )
                .await;
                return None;
            }
            if channel_can_forward {
                self.jit.mark_offline_hold_waking(payment_hash);
            } else if hold.needs_jit_open && peer_ready {
                // Keep hold persisted until open_planned_jit_channel records and persists the open
                // (or fail_jit_payment clears it).
            } else if !hold.needs_jit_open && !has_asset_channel {
                self.clear_offline_hold(&payment_hash);
            } else {
                self.jit.clear_offline_hold_waking(&payment_hash);
                return None;
            }
        }
        if channel_can_forward && self.jit.begin_direct_retry(payment_hash) {
            self.jit.clear_existing_channel_wait(payment_hash);
            self.jit.release_queued(&target, payment_hash);
            self.publish_ready_channels_to_graph(&target, &asset, &network_graph)
                .await;
            let _ = myself.send_message(FiberActorMessage::new_event(
                FiberActorEvent::RetrySendPayment(PaymentSessionKey::from(payment_hash), None),
            ));
            self.persist_jit();
            return None;
        }
        if has_asset_channel && !channel_can_forward {
            if self.jit.config().offline_hold_enabled() && !self.is_peer_available(&target) {
                if upstream_peers
                    .iter()
                    .any(|peer| self.jit_rejection_probe_rate_limited(peer, now_ms))
                {
                    self.fail_jit_payment(payment_hash, "JIT probe rate limit exceeded")
                        .await;
                    return None;
                }
                if asset.is_none() && amount < self.tlc_min_value.max(1_000) {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(payment_hash, "amount is below offline hold minimum")
                        .await;
                    return None;
                }
                let max_outgoing_abs = session
                    .request
                    .trampoline_context
                    .as_ref()
                    .and_then(|context| context.max_outgoing_tlc_expiry)
                    .unwrap_or_else(|| now_ms.saturating_add(session.request.tlc_expiry_limit));
                let needed_after_wake_ms =
                    POST_READY_SLACK_MS.saturating_add(session.request.final_tlc_expiry_delta);
                let session_deadline_cap = session
                    .created_at
                    .saturating_add(self.jit.config().offline_hold_ms());
                let max_safe_deadline = max_outgoing_abs
                    .saturating_sub(needed_after_wake_ms)
                    .min(session_deadline_cap);
                if max_safe_deadline <= now_ms {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(
                        payment_hash,
                        "remaining TLC expiry cannot cover offline hold",
                    )
                    .await;
                    return None;
                }
                let deadline_ms = now_ms
                    .saturating_add(self.jit.config().offline_hold_ms())
                    .min(max_safe_deadline);
                if let Err(reason) = self
                    .park_offline_jit_payment(
                        myself,
                        PersistedJitOfflineHold {
                            payment_hash,
                            peer: target,
                            deadline_ms,
                            held_at_ms: now_ms,
                            needs_jit_open: false,
                        },
                        upstream_peers.clone(),
                    )
                    .await
                {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(payment_hash, reason).await;
                }
                return None;
            }
            // The channel exists but is not reestablished. Wait for it instead
            // of charging an open fee or starting another channel.
            self.jit.wait_for_existing_channel(payment_hash, target);
            let _ = self.network.send_message(FiberActorMessage::new_event(
                FiberActorEvent::RetrySendPayment(PaymentSessionKey::from(payment_hash), None),
            ));
            return None;
        }
        if channel_can_forward {
            self.fail_jit_payment(
                payment_hash,
                "JIT channel could not forward the reserved payment",
            )
            .await;
            return None;
        }

        if upstream_peers
            .iter()
            .any(|peer| self.jit_rejection_probe_rate_limited(peer, now_ms))
        {
            self.fail_jit_payment(payment_hash, "JIT probe rate limit exceeded")
                .await;
            return None;
        }

        if !peer_ready {
            let peer_rejected_jit_feature = self
                .p2p_peer_features
                .get(&target)
                .is_some_and(|features| !features.supports_jit_channel());
            let offline_hold_eligible = self.jit.config().offline_hold_enabled()
                && !self.is_peer_available(&target)
                && !peer_rejected_jit_feature
                && self.jit.serves_persisted_asset(&target, &asset, now_ms);
            if !offline_hold_eligible {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "Failed to build route, no path found")
                    .await;
                return None;
            }
            if self
                .jit
                .effective_amount_exceeds_registration(&target, &asset, amount, now_ms)
            {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "amount exceeds receiver JIT maximum")
                    .await;
                return None;
            }
            if self.jit.is_in_open_cooldown(&target, now_ms) {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT channel open cooldown active for peer")
                    .await;
                return None;
            }
            if asset.is_none() && amount < self.jit.config().min_amount.max(self.tlc_min_value) {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "amount is below JIT minimum")
                    .await;
                return None;
            }
            if let Some(script) = asset.as_ref() {
                let Some(udt_policy) = self.jit.config().udt_policy(script) else {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(payment_hash, "JIT UDT script is not configured")
                        .await;
                    return None;
                };
                if amount < udt_policy.min_amount {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(payment_hash, "amount is below JIT UDT minimum")
                        .await;
                    return None;
                }
                if !check_udt_script(script) {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(payment_hash, "JIT UDT script is not in udt_whitelist")
                        .await;
                    return None;
                }
                if amount > udt_policy.max_funding {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(payment_hash, "JIT funding amount exceeds maximum")
                        .await;
                    return None;
                }
                let reserved =
                    match reserved_capacity(&self.default_shutdown_script, &Some(script.clone())) {
                        Ok(capacity) => capacity.as_u64(),
                        Err(err) => {
                            self.record_jit_rejection_probe_failure(&session);
                            self.fail_jit_payment(
                                payment_hash,
                                &format!("failed to compute JIT reserved capacity: {err}"),
                            )
                            .await;
                            return None;
                        }
                    };
                let required_ckb_capacity =
                    if self.peer_will_be_sponsored_for_reserve(&target, reserved) {
                        reserved.saturating_mul(2)
                    } else {
                        reserved
                    };
                if required_ckb_capacity > udt_policy.ckb_capacity {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(
                        payment_hash,
                        "JIT UDT cell capacity exceeds configured CKB capacity",
                    )
                    .await;
                    return None;
                }
            }
            let min_expiry_limit = session
                .request
                .final_tlc_expiry_delta
                .saturating_add(DEFAULT_TLC_EXPIRY_DELTA);
            if session.request.tlc_expiry_limit < min_expiry_limit {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(
                    payment_hash,
                    "tlc_expiry_limit is below final_tlc_expiry_delta + DEFAULT_TLC_EXPIRY_DELTA",
                )
                .await;
                return None;
            }
            if asset.is_none() {
                if self.jit.config().open_fee_required() {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment_with_code(
                        payment_hash,
                        "JIT open fee is not configured",
                        TlcErrorCode::FeeInsufficient,
                    )
                    .await;
                    return None;
                }
                let receiver_pays_open_fee = self
                    .jit
                    .effective_peer_receiver_pays_open_fee(&target, now_ms);
                let max_fee = session.request.max_fee_amount.unwrap_or(0);
                if !receiver_pays_open_fee && max_fee < self.jit.config().open_fee_amount() {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment_with_code(
                        payment_hash,
                        "trampoline fee does not cover JIT open fee",
                        TlcErrorCode::FeeInsufficient,
                    )
                    .await;
                    return None;
                }
                let reserved = match reserved_capacity(&self.default_shutdown_script, &None) {
                    Ok(capacity) => capacity.as_u64() as u128,
                    Err(err) => {
                        self.record_jit_rejection_probe_failure(&session);
                        self.fail_jit_payment(
                            payment_hash,
                            &format!("failed to compute JIT reserved capacity: {err}"),
                        )
                        .await;
                        return None;
                    }
                };
                let open_fee_carve_out = if receiver_pays_open_fee {
                    self.jit.config().open_fee_amount()
                } else {
                    0
                };
                if self
                    .jit
                    .effective_peer_requests_self_funded_reserve(&target, now_ms)
                {
                    let remote_reserved_floor = reserved.min(u128::from(
                        super::config::DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT,
                    ));
                    let cushion = self
                        .jit
                        .effective_inbound_cushion_within_registration(&target, amount, now_ms)
                        .min(
                            amount
                                .saturating_sub(remote_reserved_floor)
                                .saturating_sub(open_fee_carve_out),
                        );
                    match jit_self_funded_channel_funding_amount(
                        amount,
                        reserved,
                        remote_reserved_floor,
                        open_fee_carve_out,
                        cushion,
                        self.jit.config().max_funding,
                    ) {
                        Ok((_, tlc_amount)) => {
                            if tlc_amount < self.tlc_min_value {
                                self.record_jit_rejection_probe_failure(&session);
                                self.fail_jit_payment(
                                    payment_hash,
                                    "amount after JIT reserve carve-out is below tlc_min_value",
                                )
                                .await;
                                return None;
                            }
                        }
                        Err(reason) => {
                            self.record_jit_rejection_probe_failure(&session);
                            self.fail_jit_payment(payment_hash, reason).await;
                            return None;
                        }
                    }
                } else {
                    let tlc_amount = if open_fee_carve_out > 0 {
                        if amount <= open_fee_carve_out {
                            self.record_jit_rejection_probe_failure(&session);
                            self.fail_jit_payment(
                                payment_hash,
                                "JIT payment does not exceed open fee",
                            )
                            .await;
                            return None;
                        }
                        let net = amount - open_fee_carve_out;
                        if net < self.tlc_min_value {
                            self.record_jit_rejection_probe_failure(&session);
                            self.fail_jit_payment(
                                payment_hash,
                                "amount after JIT open fee carve-out is below tlc_min_value",
                            )
                            .await;
                            return None;
                        }
                        net
                    } else {
                        amount
                    };
                    let max_funding =
                        if self.peer_will_be_sponsored_for_reserve(&target, reserved as u64) {
                            self.jit.config().max_funding.saturating_sub(reserved)
                        } else {
                            self.jit.config().max_funding
                        };
                    let cushion = self
                        .jit
                        .effective_inbound_cushion_within_registration(&target, amount, now_ms)
                        .min(tlc_amount);
                    if let Err(reason) =
                        jit_channel_funding_amount(tlc_amount, reserved, cushion, max_funding)
                    {
                        self.record_jit_rejection_probe_failure(&session);
                        self.fail_jit_payment(payment_hash, reason).await;
                        return None;
                    }
                }
            }
            let max_outgoing_abs = session
                .request
                .trampoline_context
                .as_ref()
                .and_then(|context| context.max_outgoing_tlc_expiry)
                .unwrap_or_else(|| now_ms.saturating_add(session.request.tlc_expiry_limit));
            let needed_after_wake_ms = channel_confirmation_slack_ms(CKB_TX_TRACING_CONFIRMATIONS)
                .saturating_add(session.request.final_tlc_expiry_delta)
                .saturating_add(JIT_OFFLINE_HOLD_SAFETY_MARGIN_MS);
            let session_deadline_cap = session
                .created_at
                .saturating_add(self.jit.config().offline_hold_ms());
            let max_safe_deadline = max_outgoing_abs
                .saturating_sub(needed_after_wake_ms)
                .min(session_deadline_cap);
            if max_safe_deadline <= now_ms {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(
                    payment_hash,
                    "remaining TLC expiry cannot cover offline hold and JIT channel open",
                )
                .await;
                return None;
            }
            let deadline_ms = now_ms
                .saturating_add(self.jit.config().offline_hold_ms())
                .min(max_safe_deadline);
            if let Err(reason) = self
                .park_offline_jit_payment(
                    myself,
                    PersistedJitOfflineHold {
                        payment_hash,
                        peer: target,
                        deadline_ms,
                        held_at_ms: now_ms,
                        needs_jit_open: true,
                    },
                    upstream_peers,
                )
                .await
            {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, reason).await;
            }
            return None;
        }

        if self
            .jit
            .amount_exceeds_registration(&target, &asset, amount)
        {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(payment_hash, "amount exceeds receiver JIT maximum")
                .await;
            return None;
        }
        let peer_bucket = IpBucket::from_opt(self.p2p_peer_ips.get(&target).copied());
        if self.jit.is_in_open_cooldown_for_bucket(
            &target,
            peer_bucket,
            now_timestamp_as_millis_u64(),
        ) {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(payment_hash, "JIT channel open cooldown active for peer")
                .await;
            return None;
        }

        // jit.min_amount is a CKB shannon minimum; per-UDT min_amount is a token minimum.
        // A CKB JIT channel also inherits the node's tlc_min_value, so refuse amounts below it
        // before queueing or opening an unusable channel.
        if asset.is_none() && amount < self.jit.config().min_amount.max(self.tlc_min_value) {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(payment_hash, "amount is below JIT minimum")
                .await;
            return None;
        }
        if let Some(script) = asset.as_ref() {
            let Some(udt_policy) = self.jit.config().udt_policy(script) else {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT UDT script is not configured")
                    .await;
                return None;
            };
            if amount < udt_policy.min_amount {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "amount is below JIT UDT minimum")
                    .await;
                return None;
            }
        }

        let min_expiry_limit = session
            .request
            .final_tlc_expiry_delta
            .saturating_add(DEFAULT_TLC_EXPIRY_DELTA);
        if session.request.tlc_expiry_limit < min_expiry_limit {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(
                payment_hash,
                "tlc_expiry_limit is below final_tlc_expiry_delta + DEFAULT_TLC_EXPIRY_DELTA",
            )
            .await;
            return None;
        }

        let now = now_timestamp_as_millis_u64();
        let remaining_expiry = session
            .request
            .trampoline_context
            .as_ref()
            .and_then(|context| context.max_outgoing_tlc_expiry)
            .map(|abs| abs.saturating_sub(now))
            .unwrap_or(session.request.tlc_expiry_limit);
        let needed_expiry = channel_confirmation_slack_ms(CKB_TX_TRACING_CONFIRMATIONS)
            .saturating_add(session.request.final_tlc_expiry_delta);
        if remaining_expiry < needed_expiry {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(
                payment_hash,
                "remaining TLC expiry cannot cover JIT channel open",
            )
            .await;
            return None;
        }

        // The CKB open fee is required only when this node opens a CKB channel.
        // A UDT open charges 0. That fee is never added to the token amount.
        // A channel that already exists is paid a normal routing fee, including
        // one that is still reestablishing.
        if asset.is_none() && self.jit.service_enabled() && self.jit.serves_asset(&target, &asset) {
            if self.jit.config().open_fee_required() {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment_with_code(
                    payment_hash,
                    "JIT open fee is not configured",
                    TlcErrorCode::FeeInsufficient,
                )
                .await;
                return None;
            }
            let max_fee = session.request.max_fee_amount.unwrap_or(0);
            if !self.jit.peer_receiver_pays_open_fee(&target)
                && max_fee < self.jit.config().open_fee_amount()
            {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment_with_code(
                    payment_hash,
                    "trampoline fee does not cover JIT open fee",
                    TlcErrorCode::FeeInsufficient,
                )
                .await;
                return None;
            }
        }

        if let Some(script) = asset.as_ref() {
            let Some(udt_policy) = self.jit.config().udt_policy(script) else {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT UDT script is not configured")
                    .await;
                return None;
            };
            if !check_udt_script(script) {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT UDT script is not in udt_whitelist")
                    .await;
                return None;
            }
            if amount > udt_policy.max_funding {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT funding amount exceeds maximum")
                    .await;
                return None;
            }
        }

        if self.jit.has_open(&target) {
            if !self.jit.enqueue(target, payment_hash) {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT payment queue limit reached")
                    .await;
                return None;
            }
            self.persist_jit();
            self.clear_offline_hold(&payment_hash);
            return None;
        }
        if self
            .peer_channel_index
            .opening_channel_count_by_peer(&target)
            > 0
        {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(
                payment_hash,
                "no route to peer and another channel open is in progress",
            )
            .await;
            return None;
        }

        let (
            funding_amount,
            funding_udt_type_script,
            pre_broadcast_reserve_ckb,
            open_fee_carve_out,
        ) = if let Some(script) = asset.clone() {
            let Some(udt_policy) = self.jit.config().udt_policy(&script) else {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(payment_hash, "JIT UDT script is not configured")
                    .await;
                return None;
            };
            // funding_amount is the token count. The CKB locked for the cell is
            // the protocol reserved capacity, checked against the configured budget.
            let reserved =
                match reserved_capacity(&self.default_shutdown_script, &Some(script.clone())) {
                    Ok(capacity) => capacity.as_u64(),
                    Err(err) => {
                        self.record_jit_rejection_probe_failure(&session);
                        self.fail_jit_payment(
                            payment_hash,
                            &format!("failed to compute JIT reserved capacity: {err}"),
                        )
                        .await;
                        return None;
                    }
                };
            let required_ckb_capacity =
                if self.peer_will_be_sponsored_for_reserve(&target, reserved) {
                    reserved.saturating_mul(2)
                } else {
                    reserved
                };
            if required_ckb_capacity > udt_policy.ckb_capacity {
                self.record_jit_rejection_probe_failure(&session);
                self.fail_jit_payment(
                    payment_hash,
                    "JIT UDT cell capacity exceeds configured CKB capacity",
                )
                .await;
                return None;
            }
            (amount, Some(script), None, 0u128)
        } else {
            let reserved = match reserved_capacity(&self.default_shutdown_script, &None) {
                Ok(capacity) => capacity.as_u64() as u128,
                Err(err) => {
                    self.record_jit_rejection_probe_failure(&session);
                    self.fail_jit_payment(
                        payment_hash,
                        &format!("failed to compute JIT reserved capacity: {err}"),
                    )
                    .await;
                    return None;
                }
            };
            let open_fee_carve_out = if self.jit.peer_receiver_pays_open_fee(&target) {
                self.jit.config().open_fee_amount()
            } else {
                0
            };
            if self.jit.peer_requests_self_funded_reserve(&target) {
                let remote_reserved_floor = reserved.min(u128::from(
                    super::config::DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT,
                ));
                let cushion = self
                    .jit
                    .inbound_cushion_within_registration(&target, amount)
                    .min(
                        amount
                            .saturating_sub(remote_reserved_floor)
                            .saturating_sub(open_fee_carve_out),
                    );
                match jit_self_funded_channel_funding_amount(
                    amount,
                    reserved,
                    remote_reserved_floor,
                    open_fee_carve_out,
                    cushion,
                    self.jit.config().max_funding,
                ) {
                    Ok((funding_amount, tlc_amount)) => {
                        if tlc_amount < self.tlc_min_value {
                            self.record_jit_rejection_probe_failure(&session);
                            self.fail_jit_payment(
                                payment_hash,
                                "amount after JIT reserve carve-out is below tlc_min_value",
                            )
                            .await;
                            return None;
                        }
                        let max_reserve_from_payment = u64::try_from(
                            amount
                                .saturating_sub(open_fee_carve_out)
                                .saturating_sub(self.tlc_min_value.max(1)),
                        )
                        .unwrap_or(u64::MAX);
                        let clamped_reserve = u64::try_from(
                            self.jit.config().max_funding.saturating_sub(funding_amount),
                        )
                        .unwrap_or(u64::MAX)
                        .min(reserved as u64)
                        .min(max_reserve_from_payment);
                        (
                            funding_amount,
                            None,
                            Some(clamped_reserve),
                            open_fee_carve_out,
                        )
                    }
                    Err(reason) => {
                        self.record_jit_rejection_probe_failure(&session);
                        self.fail_jit_payment(payment_hash, reason).await;
                        return None;
                    }
                }
            } else {
                let tlc_amount = if open_fee_carve_out > 0 {
                    if amount <= open_fee_carve_out {
                        self.record_jit_rejection_probe_failure(&session);
                        self.fail_jit_payment(payment_hash, "JIT payment does not exceed open fee")
                            .await;
                        return None;
                    }
                    let net = amount - open_fee_carve_out;
                    if net < self.tlc_min_value {
                        self.record_jit_rejection_probe_failure(&session);
                        self.fail_jit_payment(
                            payment_hash,
                            "amount after JIT open fee carve-out is below tlc_min_value",
                        )
                        .await;
                        return None;
                    }
                    net
                } else {
                    amount
                };
                let max_funding =
                    if self.peer_will_be_sponsored_for_reserve(&target, reserved as u64) {
                        self.jit.config().max_funding.saturating_sub(reserved)
                    } else {
                        self.jit.config().max_funding
                    };
                let cushion = self
                    .jit
                    .inbound_cushion_within_registration(&target, amount)
                    .min(tlc_amount);
                let funding_amount =
                    match jit_channel_funding_amount(tlc_amount, reserved, cushion, max_funding) {
                        Ok(total) => total,
                        Err(reason) => {
                            self.record_jit_rejection_probe_failure(&session);
                            self.fail_jit_payment(payment_hash, reason).await;
                            return None;
                        }
                    };
                (funding_amount, None, None, open_fee_carve_out)
            }
        };
        if self.jit.opens_in_flight_count() >= self.jit.config().max_inflight_opens {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(payment_hash, "JIT pending channel limit reached")
                .await;
            return None;
        }
        let ip_limit = self.jit.effective_ip_open_limit(peer_bucket);
        if self.jit.inflight_opens_for_ip(peer_bucket) >= ip_limit {
            self.record_jit_rejection_probe_failure(&session);
            self.fail_jit_payment(payment_hash, "JIT per-IP pending channel limit reached")
                .await;
            return None;
        }

        let open_channel = OpenChannelCommand {
            pubkey: target,
            funding_amount,
            public: false,
            one_way: false,
            shutdown_script: None,
            funding_udt_type_script,
            commitment_fee_rate: None,
            commitment_delay_epoch: None,
            funding_fee_rate: None,
            tlc_expiry_delta: None,
            // UDT amounts are token units, not shannons, so the node's CKB
            // minimum must not apply. A CKB open leaves this unset and uses
            // that configured minimum.
            tlc_min_value: asset.as_ref().map(|_| 0),
            tlc_fee_proportional_millionths: Some(0),
            max_tlc_value_in_flight: None,
            max_tlc_number_in_flight: None,
        };

        // Placeholder until OpenPlannedJitChannel replaces it with the real channel id.
        self.jit
            .record_open_with_bucket(target, Hash256::default(), payment_hash, peer_bucket);
        Some((open_channel, pre_broadcast_reserve_ckb, open_fee_carve_out))
    }

    async fn open_planned_jit_channel(
        &mut self,
        myself: &FiberActorRef,
        payment_hash: Hash256,
        open_channel: OpenChannelCommand,
        pre_broadcast_reserve_ckb: Option<u64>,
        open_fee_carve_out: u128,
        network_graph: Arc<RwLock<NetworkGraph<S>>>,
    ) {
        let target = open_channel.pubkey;
        if !self.planned_jit_open_still_current(payment_hash, &target)
            || !self.is_peer_available(&target)
            || !self
                .jit
                .serves_asset(&target, &open_channel.funding_udt_type_script)
        {
            debug!(
                "Skipping planned JIT open for {payment_hash:?} because the payment or registration is no longer current"
            );
            if self.planned_jit_open_still_current(payment_hash, &target) {
                self.fail_jit_payment(payment_hash, "Failed to build route, no path found")
                    .await;
            } else if self
                .store
                .get_payment_session(payment_hash)
                .is_some_and(|s| !s.status.is_final())
                && !self.jit_upstream_still_held(payment_hash)
            {
                self.fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                    .await;
            } else {
                self.drop_planned_slot_if_owned(payment_hash, &target).await;
                self.persist_jit();
            }
            self.drain_jit_pumps(myself, network_graph).await;
            return;
        }
        let jit_timeout = Some(
            self.channel_ephemeral_config
                .funding_timeout_seconds
                .min(DEFAULT_JIT_FUNDING_TIMEOUT_SECONDS),
        );
        let pre_broadcast_jit = pre_broadcast_reserve_ckb.is_some();
        let sponsor_remote_reserve_max_ckb = if let Some(reserve_ckb) = pre_broadcast_reserve_ckb {
            let remaining = u64::try_from(
                self.jit
                    .config()
                    .max_funding
                    .saturating_sub(open_channel.funding_amount),
            )
            .unwrap_or(u64::MAX);
            Some(reserve_ckb.min(remaining))
        } else if self.jit.config().sponsor_receiver_reserve {
            match reserved_capacity(
                &self.default_shutdown_script,
                &open_channel.funding_udt_type_script,
            ) {
                Ok(local_reserved) => {
                    let local_reserved = local_reserved.as_u64();
                    let remaining_budget = match open_channel.funding_udt_type_script.as_ref() {
                        Some(script) => self
                            .jit
                            .config()
                            .udt_policy(script)
                            .map_or(0, |policy| policy.ckb_capacity)
                            .saturating_sub(local_reserved),
                        None => u64::try_from(
                            self.jit
                                .config()
                                .max_funding
                                .saturating_sub(open_channel.funding_amount),
                        )
                        .unwrap_or(u64::MAX),
                    };
                    let cap = remaining_budget.min(local_reserved);
                    self.peer_will_be_sponsored_for_reserve(&target, cap)
                        .then_some(cap)
                }
                Err(err) => {
                    error!(
                        "Failed to compute reserved capacity for JIT channel to {target:?}: {err}"
                    );
                    self.fail_jit_payment(
                        payment_hash,
                        &format!("failed to compute JIT reserved capacity: {err}"),
                    )
                    .await;
                    self.drain_jit_pumps(myself, network_graph).await;
                    self.persist_jit();
                    return;
                }
            }
        } else {
            None
        };
        let peer_bucket = self
            .jit
            .open_ip_bucket(&target)
            .unwrap_or_else(|| IpBucket::from_opt(self.p2p_peer_ips.get(&target).copied()));
        match Box::pin(self.create_outbound_channel_with_sponsor(
            open_channel,
            network_graph.clone(),
            sponsor_remote_reserve_max_ckb,
            jit_timeout,
            pre_broadcast_jit,
        ))
        .await
        {
            Ok((_, channel_id)) => {
                if let Some(reserve_ckb) = pre_broadcast_reserve_ckb {
                    self.jit.record_pre_broadcast(
                        channel_id,
                        target,
                        payment_hash,
                        reserve_ckb,
                        peer_bucket,
                    );
                    // Persist pre-broadcast hold immediately at channel spawn so a
                    // restart before EnterPreBroadcastJitReady never drops the hold.
                    self.store
                        .insert_pre_broadcast_jit(PersistedPreBroadcastJit {
                            channel_id,
                            peer: target,
                            payment_hash,
                            reserve_ckb,
                            broadcast_authorized: false,
                            broadcast_started: false,
                            open_fee_carve_out,
                        });
                } else if let Some(sponsored_cap) = sponsor_remote_reserve_max_ckb {
                    self.jit
                        .reserve_sponsored_open(target, channel_id, sponsored_cap);
                }
                if !self.planned_jit_open_still_current(payment_hash, &target) {
                    debug!(
                        "Abandoning JIT channel {channel_id:?} opened after {payment_hash:?} was cancelled"
                    );
                    self.store.delete_pre_broadcast_jit(&channel_id);
                    self.jit.remove_pre_broadcast(&channel_id);
                    self.jit.remove_carve_out(&channel_id);
                    let upstream_gone = self
                        .store
                        .get_payment_session(payment_hash)
                        .is_some_and(|s| !s.status.is_final())
                        && !self.jit_upstream_still_held(payment_hash);
                    if self.jit.open_payment(&target) == Some(payment_hash) {
                        self.jit.record_open_with_bucket(
                            target,
                            channel_id,
                            payment_hash,
                            peer_bucket,
                        );
                        if upstream_gone {
                            self.fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                                .await;
                        } else {
                            self.drop_planned_slot_if_owned(payment_hash, &target).await;
                        }
                    } else {
                        self.abandon_idle_jit_opens(None, vec![channel_id]).await;
                        if upstream_gone {
                            self.fail_jit_payment(payment_hash, "upstream TLC is no longer held")
                                .await;
                        }
                    }
                    self.drain_jit_pumps(myself, network_graph).await;
                    self.persist_jit();
                    return;
                }
                self.jit
                    .record_open_with_bucket(target, channel_id, payment_hash, peer_bucket);
                self.persist_jit();
                self.clear_offline_hold(&payment_hash);
                if open_fee_carve_out > 0 || pre_broadcast_reserve_ckb.is_some() {
                    if let Some(session) = self.store.get_payment_session(payment_hash) {
                        self.jit.record_carve_out(PersistedJitCarveOut {
                            channel_id,
                            payment_hash,
                            original_amount: session.request.amount,
                            open_fee_carve_out,
                            reserve_carve_out: pre_broadcast_reserve_ckb.unwrap_or(0),
                        });
                    }
                }
                debug_event!(self.network, "JitChannelOpening");
            }
            Err(err) => {
                error!("Failed to open JIT channel to {target:?}: {err}");
                self.fail_jit_payment(payment_hash, &format!("failed to open JIT channel: {err}"))
                    .await;
                self.drain_jit_pumps(myself, network_graph).await;
            }
        }
        self.persist_jit();
    }

    async fn drop_planned_slot_if_owned(&mut self, payment_hash: Hash256, target: &Pubkey) {
        if self.jit.open_payment(target) != Some(payment_hash) {
            return;
        }
        self.clear_offline_hold(&payment_hash);
        let (peer, ip_bucket, channel_ids) = self.jit.detach_with_bucket(payment_hash);
        self.abandon_idle_jit_opens(
            peer.map(|peer| (peer, ip_bucket, payment_hash)),
            channel_ids,
        )
        .await;
    }

    fn planned_jit_open_still_current(&self, payment_hash: Hash256, target: &Pubkey) -> bool {
        let Some(session) = self.store.get_payment_session(payment_hash) else {
            return false;
        };
        self.jit.open_payment(target) == Some(payment_hash)
            && !session.status.is_final()
            && self.jit_upstream_still_held(payment_hash)
    }

    fn on_jit_channel_register(&mut self, peer_pubkey: Pubkey, register: JitRegistration) -> bool {
        if !self.p2p_peers.contains_key(&peer_pubkey)
            && !self.in_process_peers.contains_key(&peer_pubkey)
        {
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        let is_lsp_ack = self.jit.lsp_pubkey() == Some(peer_pubkey);
        if !self.jit.service_enabled() && !is_lsp_ack {
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        let asset_supported = if is_lsp_ack {
            self.jit
                .config()
                .receiver_max_amount(&register.funding_udt_type_script)
                .is_some()
        } else {
            match register.funding_udt_type_script.as_ref() {
                None => self.jit.config().serves_ckb(),
                Some(script) => self.jit.config().udt_policy(script).is_some(),
            }
        };
        if !asset_supported {
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        if is_lsp_ack {
            // Init carries the peer's features. An acknowledgement that arrives
            // before that is held and applied after this node sends its own register.
            if !self.p2p_peer_features.contains_key(&peer_pubkey) {
                self.jit.queue_register(peer_pubkey, register);
                return false;
            }
            if !self.peer_advertises_jit(&peer_pubkey) {
                debug!(
                    peer = format!("{peer_pubkey:?}"),
                    "Ignoring JIT acknowledgement: peer does not advertise JIT_CHANNEL"
                );
                debug_event!(self.network, "JitChannelRegisterRejected");
                return false;
            }
            self.note_jit_lsp_ack(peer_pubkey, &register);
            return false;
        }
        if !self.p2p_peer_features.contains_key(&peer_pubkey) {
            if !self.jit.queue_register(peer_pubkey, register) {
                debug_event!(self.network, "JitChannelRegisterRejected");
            }
            return false;
        }
        self.apply_jit_channel_register(peer_pubkey, register)
    }

    fn peer_advertises_jit(&self, peer_pubkey: &Pubkey) -> bool {
        self.features.supports_jit_channel()
            && self
                .p2p_peer_features
                .get(peer_pubkey)
                .is_some_and(|features| features.supports_jit_channel())
    }

    fn note_jit_lsp_ack(&mut self, peer_pubkey: Pubkey, register: &JitRegistration) {
        let mut flags = 0;
        if register.self_funded_reserve {
            flags |= JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE;
        }
        if register.receiver_pays_open_fee {
            flags |= JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE;
        }
        let accepted = self.jit.accept_lsp(
            peer_pubkey,
            &JitChannelRegister {
                funding_udt_type_script: register.funding_udt_type_script.clone(),
                max_amount: register.max_amount,
                open_fee: register.open_fee,
                min_amount: register.min_amount,
                flags,
            },
        );
        if !accepted {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Ignoring JIT registration acknowledgement with unexpected terms"
            );
            debug_event!(self.network, "JitChannelRegisterRejected");
            return;
        }
        debug_event!(self.network, "JitChannelRegisterAccepted");
    }

    fn apply_jit_channel_register(
        &mut self,
        peer_pubkey: Pubkey,
        register: JitRegistration,
    ) -> bool {
        if !self.jit.service_enabled() {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Rejecting JitChannelRegister: service disabled"
            );
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        let Some(features) = self.p2p_peer_features.get(&peer_pubkey) else {
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        };
        if !features.supports_jit_channel() || !self.features.supports_jit_channel() {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Rejecting JitChannelRegister: missing JIT_CHANNEL feature"
            );
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        let peer_bucket = IpBucket::from_opt(self.p2p_peer_ips.get(&peer_pubkey).copied());
        const MAX_JIT_REGISTRATIONS_PER_IP: usize = 16;
        if !self.jit.has_registration(&peer_pubkey)
            && self.jit.registration_count_for_bucket(peer_bucket) >= MAX_JIT_REGISTRATIONS_PER_IP
        {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Rejecting JitChannelRegister: per-IP registration limit reached"
            );
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        if register.max_amount == 0 {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Rejecting JitChannelRegister: max_amount must be positive"
            );
            debug_event!(self.network, "JitChannelRegisterRejected");
            return false;
        }
        let (open_fee, min_amount) = if let Some(script) = register.funding_udt_type_script.as_ref()
        {
            // UDT charges 0. The configured CKB fee is not quoted and is not
            // added to the token amount. A script this node does not fund is silence.
            let Some(policy) = self.jit.config().udt_policy(script) else {
                debug!(
                    peer = format!("{peer_pubkey:?}"),
                    "Rejecting JitChannelRegister: UDT script is not configured"
                );
                debug_event!(self.network, "JitChannelRegisterRejected");
                return false;
            };
            if !check_udt_script(script) {
                warn!(
                    peer = format!("{peer_pubkey:?}"),
                    "Rejecting JitChannelRegister: UDT script is not in ckb.udt_whitelist"
                );
                debug_event!(self.network, "JitChannelRegisterRejected");
                return false;
            }
            if policy.max_funding == 0 {
                debug!(
                    peer = format!("{peer_pubkey:?}"),
                    "Rejecting JitChannelRegister: UDT max_funding is 0"
                );
                debug_event!(self.network, "JitChannelRegisterRejected");
                return false;
            }
            match reserved_capacity(&self.default_shutdown_script, &Some(script.clone())) {
                Ok(cap) => {
                    let cap = cap.as_u64();
                    let required = if self.peer_will_be_sponsored_for_reserve(&peer_pubkey, cap) {
                        cap.saturating_mul(2)
                    } else {
                        cap
                    };
                    if required > policy.ckb_capacity {
                        debug!(
                            peer = format!("{peer_pubkey:?}"),
                            "Rejecting JitChannelRegister: UDT ckb_capacity is below reserved capacity"
                        );
                        debug_event!(self.network, "JitChannelRegisterRejected");
                        return false;
                    }
                }
                Err(err) => {
                    debug!(
                        peer = format!("{peer_pubkey:?}"),
                        %err,
                        "Rejecting JitChannelRegister: failed to compute UDT reserved capacity"
                    );
                    debug_event!(self.network, "JitChannelRegisterRejected");
                    return false;
                }
            }
            (0, policy.min_amount)
        } else {
            if !self.jit.config().serves_ckb() {
                debug!(
                    peer = format!("{peer_pubkey:?}"),
                    "Rejecting JitChannelRegister: node is configured for UDT JIT only"
                );
                debug_event!(self.network, "JitChannelRegisterRejected");
                return false;
            }
            let open_fee = match self.jit.quoted_open_fee() {
                Ok(open_fee) => open_fee,
                Err(reason) => {
                    debug!(
                        peer = format!("{peer_pubkey:?}"),
                        "Rejecting JitChannelRegister: {reason}"
                    );
                    debug_event!(self.network, "JitChannelRegisterRejected");
                    return false;
                }
            };
            (
                open_fee,
                self.jit.config().min_amount.max(self.tlc_min_value),
            )
        };
        let mut register = register;
        register.open_fee = open_fee;
        let is_ckb = register.funding_udt_type_script.is_none();
        let allow_carve_out =
            self.jit.config().self_funded_reserve && is_ckb && register.self_funded_reserve;
        let receiver_pays_open_fee = allow_carve_out && register.receiver_pays_open_fee;
        register.self_funded_reserve = allow_carve_out;
        register.receiver_pays_open_fee = receiver_pays_open_fee;
        register.min_amount = min_amount;
        if let Some(existing) = self
            .jit
            .registration(&peer_pubkey, &register.funding_udt_type_script)
        {
            if existing != &register {
                debug!(
                    peer = format!("{peer_pubkey:?}"),
                    "Rejecting conflicting mid-session JitChannelRegister update"
                );
                debug_event!(self.network, "JitChannelRegisterRejected");
                return false;
            }
        }
        self.jit
            .insert_registration_with_bucket(peer_pubkey, register.clone(), peer_bucket);
        if self.jit.config().offline_hold_enabled() {
            let has_channel_history = !self
                .store
                .get_channel_ids_by_pubkey(&peer_pubkey)
                .is_empty();
            let (persisted, evicted) = self.jit.upsert_persisted_registration(
                peer_pubkey,
                register.clone(),
                peer_bucket,
                has_channel_history,
                now_timestamp_as_millis_u64(),
            );
            for evicted_peer in evicted {
                self.store.delete_jit_registration(&evicted_peer);
            }
            if let Some(persisted) = persisted {
                self.store.insert_jit_registration(persisted);
            }
        }
        debug_event!(self.network, "JitChannelRegistered");
        let mut flags = 0;
        if register.self_funded_reserve {
            flags |= JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE;
        }
        if register.receiver_pays_open_fee {
            flags |= JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE;
        }
        let ack_message = FiberMessage::jit_channel_register(JitChannelRegister {
            funding_udt_type_script: register.funding_udt_type_script,
            max_amount: register.max_amount,
            open_fee: register.open_fee,
            min_amount: register.min_amount,
            flags,
        });
        let ack = FiberMessageWithTarget::new(peer_pubkey, ack_message);
        self.network
            .send_message(FiberActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(ack),
            ))
            .expect(ASSUME_NETWORK_ACTOR_ALIVE);
        true
    }

    fn classify_jit_open(
        &self,
        peer_pubkey: Pubkey,
        open_channel: &OpenChannelV2,
    ) -> JitInboundOpen {
        let another_open_in_progress = self
            .to_be_accepted_channels
            .pending_accept_count(&peer_pubkey)
            > 1
            || self
                .peer_channel_index
                .opening_channel_count_by_peer(&peer_pubkey)
                > 0;
        let is_ckb = open_channel.funding_udt_type_script.is_none();
        let min_funding_floor = if is_ckb { self.tlc_min_value.max(1) } else { 1 };
        self.jit.classify_open(
            peer_pubkey,
            open_channel,
            another_open_in_progress,
            min_funding_floor,
            || {
                let mut expected_credit = 0u128;
                if is_ckb {
                    if open_channel.is_jit_reserve_carve_out() {
                        if let Ok(cap) = reserved_capacity(&self.default_shutdown_script, &None) {
                            expected_credit =
                                expected_credit.saturating_add(u128::from(cap.as_u64()));
                        }
                    }
                    if self.jit.lsp_receiver_pays_open_fee(&None) {
                        expected_credit = expected_credit
                            .saturating_add(self.jit.lsp_open_fee(&None).unwrap_or(0));
                    }
                }
                let max_existing_ready_remote_balance = self
                    .peer_channel_index
                    .get_channels(&peer_pubkey)
                    .into_iter()
                    .flatten()
                    .filter_map(|channel_id| {
                        let ch = self.store.get_channel_actor_state(&channel_id)?;
                        if ch.state == ChannelState::ChannelReady
                            && !self
                                .store
                                .get_jit_reserve_credit(&channel_id)
                                .is_some_and(|credit| credit.awaiting_funding_confirmation)
                            && ch.funding_udt_type_script == open_channel.funding_udt_type_script
                            && ch.remote_tlc_info.as_ref().is_some_and(|info| info.enabled)
                        {
                            Some(
                                ch.get_remote_balance()
                                    .saturating_sub(ch.get_received_tlc_balance().unwrap_or(0)),
                            )
                        } else {
                            None
                        }
                    })
                    .max()
                    .unwrap_or(0);
                let min_invoice_amount = expected_credit
                    .saturating_add(1)
                    .max(max_existing_ready_remote_balance.saturating_add(1));
                let require_preimage = is_ckb
                    && (open_channel.is_jit_reserve_carve_out()
                        || (self.jit.lsp_receiver_pays_open_fee(&None)
                            && self.jit.lsp_open_fee(&None).unwrap_or(0) > 0));
                self.store.has_active_jit_invoice(
                    &peer_pubkey,
                    &open_channel.funding_udt_type_script,
                    min_invoice_amount,
                    require_preimage,
                )
            },
        )
    }

    async fn maybe_send_jit_channel_register(&mut self, peer_pubkey: Pubkey) {
        let Some(lsp) = self.jit.lsp_pubkey() else {
            return;
        };
        if lsp != peer_pubkey {
            return;
        }
        let Some(features) = self.p2p_peer_features.get(&peer_pubkey) else {
            return;
        };
        if !features.supports_jit_channel() || !self.features.supports_jit_channel() {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Skipping JitChannelRegister: peer or local node does not advertise JIT_CHANNEL"
            );
            return;
        }
        let assets = self.jit.config().receiver_configured_assets();
        if assets.is_empty() {
            debug!(
                peer = format!("{peer_pubkey:?}"),
                "Skipping JitChannelRegister: no JIT asset has max_amount set"
            );
            return;
        }
        let self_funded_reserve = if assets.contains(&None) {
            let local_reserved = reserved_capacity(&self.default_shutdown_script, &None)
                .map(|c| c.as_u64())
                .unwrap_or(0);
            // Include a tx-fee margin so a wallet holding just the bare cell reserve
            // without fee capacity still requests self-funded reserve carve-out.
            const JIT_SELF_FUNDED_TX_FEE_MARGIN: u64 = 100_000;
            const SPENDABLE_BALANCE_TIMEOUT_MS: u64 = 5_000;
            let required_balance = local_reserved.saturating_add(JIT_SELF_FUNDED_TX_FEE_MARGIN);
            if local_reserved == 0 {
                false
            } else {
                match call_t!(
                    self.chain_actor,
                    |reply| CkbChainMessage::GetSpendableCkbBalance {
                        min_capacity: required_balance,
                        reply,
                    },
                    SPENDABLE_BALANCE_TIMEOUT_MS
                ) {
                    Ok(Ok(spendable)) => spendable < required_balance,
                    Ok(Err(err)) => {
                        debug!(
                            peer = format!("{peer_pubkey:?}"),
                            %err,
                            "Unable to query spendable CKB balance for JIT register; requesting self-funded reserve carve-out"
                        );
                        true
                    }
                    Err(err) => {
                        warn!(
                            peer = format!("{peer_pubkey:?}"),
                            %err,
                            "Failed to reach chain actor for JIT spendable balance; requesting self-funded reserve carve-out"
                        );
                        true
                    }
                }
            }
        } else {
            false
        };
        for asset in assets {
            if let Some(script) = asset.as_ref() {
                if !check_udt_script(script) {
                    warn!(
                        peer = format!("{peer_pubkey:?}"),
                        "Skipping JitChannelRegister: UDT script is not in ckb.udt_whitelist"
                    );
                    continue;
                }
            }
            let Some(outbound) = self
                .jit
                .outbound_register(&asset, asset.is_none() && self_funded_reserve)
            else {
                continue;
            };
            let outbound_self_funded = outbound.self_funded_reserve();
            let outbound_receiver_pays_fee = outbound.receiver_pays_open_fee();
            let message = FiberMessage::jit_channel_register(outbound);
            match self.send_fiber_message(&peer_pubkey, message).await {
                Ok(()) => {
                    self.jit.record_outbound_register(
                        asset,
                        outbound_self_funded,
                        outbound_receiver_pays_fee,
                    );
                    debug_event!(self.network, "JitChannelRegisterSent");
                }
                Err(err) => {
                    error!(
                        peer = format!("{peer_pubkey:?}"),
                        %err,
                        "Failed to send JitChannelRegister"
                    );
                }
            }
        }
    }

    async fn resolve_funding_tx_lock_group_indices(
        &self,
        funding_tx: &Transaction,
    ) -> Result<Option<Vec<usize>>, ()> {
        let mut lock_scripts = Vec::with_capacity(funding_tx.raw().inputs().len());
        for input in funding_tx.raw().inputs() {
            let out_point = input.previous_output();
            let resp = self
                .chain_client
                .get_transaction(out_point.tx_hash().unpack())
                .await
                .map_err(|_| ())?;
            let Some(prev_tx) = resp.transaction else {
                return Ok(None);
            };
            let index: u32 = out_point.index().unpack();
            let Some(output) = prev_tx.outputs().get(index as usize) else {
                return Ok(None);
            };
            lock_scripts.push(output.lock());
        }
        Ok(Some(lock_group_leading_witness_indices(&lock_scripts)))
    }

    async fn is_funding_tx_witnesses_complete(&self, funding_tx: &Transaction) -> bool {
        match self.resolve_funding_tx_lock_group_indices(funding_tx).await {
            Ok(required) => {
                funding_tx_witnesses_complete_with_lock_groups(funding_tx, required.as_deref())
            }
            Err(()) => false,
        }
    }

    fn record_jit_rejection_probe_failure(&mut self, session: &PaymentSession) {
        let now_ms = now_timestamp_as_millis_u64();
        let Some(context) = session.request.trampoline_context.as_ref() else {
            return;
        };
        let peers: Vec<Pubkey> = context
            .previous_tlcs
            .iter()
            .filter_map(|prev| {
                self.peer_channel_index
                    .get_peer_by_channel_id(&prev.prev_channel_id)
            })
            .collect();
        for peer in peers {
            self.record_jit_rejection_probe_failure_for_peer(peer, now_ms);
        }
    }

    fn promote_authorized_pre_broadcast_jits(&self) {
        for mut record in self.store.iter_pre_broadcast_jits() {
            if !record.broadcast_authorized
                && (record.broadcast_started
                    || self
                        .pre_broadcast_has_valid_preimage(record.payment_hash, record.channel_id))
            {
                record.broadcast_authorized = true;
                self.store.insert_pre_broadcast_jit(record);
            }
        }
    }

    async fn maybe_broadcast_pre_broadcast_jit(&mut self, session: &PaymentSession) {
        if session.request.upstream_tlc_key.is_some() || session.payment_preimage().is_none() {
            return;
        }
        let payment_hash = session.request.payment_hash;
        let records: Vec<PersistedPreBroadcastJit> = self
            .store
            .iter_pre_broadcast_jits()
            .into_iter()
            .filter(|record| {
                record.payment_hash == payment_hash
                    && !record.broadcast_started
                    && (record.broadcast_authorized
                        || self.pre_broadcast_has_valid_preimage(payment_hash, record.channel_id))
            })
            .collect();
        for mut record in records {
            // Durably authorize broadcast BEFORE touching the network or settling upstream.
            if !record.broadcast_authorized {
                record.broadcast_authorized = true;
                self.store.insert_pre_broadcast_jit(record.clone());
            }
            self.broadcast_pre_broadcast_jit_record(&record).await;
        }
    }

    fn pre_broadcast_has_valid_preimage(&self, payment_hash: Hash256, channel_id: Hash256) -> bool {
        let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
            return false;
        };
        if channel.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
            tlc.payment_hash == payment_hash
                && matches!(
                    tlc.removed_reason,
                    Some(RemoveTlcReason::RemoveTlcFulfill(_))
                )
        }) {
            return true;
        }
        if let Some(outpoint) = channel.get_funding_transaction_outpoint() {
            let session_key = PaymentSessionKey::from(payment_hash);
            if self
                .store
                .get_attempts(session_key)
                .into_iter()
                .any(|attempt| {
                    attempt.preimage.is_some() && attempt.first_hop_channel_outpoint_eq(&outpoint)
                })
            {
                return true;
            }
        }
        false
    }

    async fn broadcast_pre_broadcast_jit_record(&mut self, record: &PersistedPreBroadcastJit) {
        let channel_id = record.channel_id;
        let Some(mut channel) = self.store.get_channel_actor_state(&channel_id) else {
            warn!(
                channel_id = ?channel_id,
                "Cannot broadcast authorized pre-broadcast JIT funding tx: channel missing; deleting orphaned record"
            );
            self.store.delete_pre_broadcast_jit(&channel_id);
            self.jit.remove_pre_broadcast(&channel_id);
            return;
        };
        if channel.funding_tx_confirmed_at.is_some()
            || matches!(channel.state, ChannelState::Closed(_))
        {
            self.store.delete_pre_broadcast_jit(&channel_id);
            self.jit.remove_pre_broadcast(&channel_id);
            return;
        }
        let Some(mut funding_tx) = channel.funding_tx.clone() else {
            warn!(
                channel_id = ?channel_id,
                "Cannot broadcast authorized pre-broadcast JIT funding tx: funding_tx missing"
            );
            return;
        };
        // Complete deferred local funding signing now that preimage authorization is durable.
        let needs_signing = !self.is_funding_tx_witnesses_complete(&funding_tx).await;
        if needs_signing {
            let mut signed_res = match call_t!(
                self.chain_actor,
                CkbChainMessage::Sign,
                DEFAULT_CHAIN_ACTOR_TIMEOUT,
                funding_tx.clone().into()
            ) {
                Ok(Ok(signed)) => signed,
                Ok(Err(err)) => {
                    warn!(
                        channel_id = ?channel_id,
                        %err,
                        "Failed to sign authorized pre-broadcast JIT funding tx; scheduling retry"
                    );
                    self.network.send_after(Duration::from_secs(5), move || {
                        FiberActorMessage::new_command(FiberActorCommand::BroadcastPreBroadcastJit(
                            channel_id,
                        ))
                    });
                    return;
                }
                Err(err) => {
                    warn!(
                        channel_id = ?channel_id,
                        %err,
                        "Failed to reach chain actor to sign authorized pre-broadcast JIT funding tx; scheduling retry"
                    );
                    self.network.send_after(Duration::from_secs(5), move || {
                        FiberActorMessage::new_command(FiberActorCommand::BroadcastPreBroadcastJit(
                            channel_id,
                        ))
                    });
                    return;
                }
            };
            let signed_tx = signed_res.take().expect("signed tx").data();
            if let Some(channel_actor) = self.channels.get(&channel_id).cloned() {
                match call_t!(
                    channel_actor,
                    |reply| ChannelActorMessage::Command(ChannelCommand::FundingTxSigned(
                        signed_tx.clone(),
                        reply,
                    )),
                    PEER_CHANNEL_RESPONSE_TIMEOUT
                ) {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        warn!(
                            channel_id = ?channel_id,
                            %err,
                            "Channel rejected FundingTxSigned for authorized pre-broadcast JIT; scheduling retry"
                        );
                        self.network.send_after(Duration::from_secs(5), move || {
                            FiberActorMessage::new_command(
                                FiberActorCommand::BroadcastPreBroadcastJit(channel_id),
                            )
                        });
                        return;
                    }
                    Err(err) => {
                        warn!(
                            channel_id = ?channel_id,
                            %err,
                            "Failed to send FundingTxSigned for authorized pre-broadcast JIT; scheduling retry"
                        );
                        self.network.send_after(Duration::from_secs(5), move || {
                            FiberActorMessage::new_command(
                                FiberActorCommand::BroadcastPreBroadcastJit(channel_id),
                            )
                        });
                        return;
                    }
                }
            } else {
                channel.funding_tx = Some(signed_tx.clone());
                self.store.update_channel_funding_tx(channel);
            }
            funding_tx = signed_tx;
        } else if !record.broadcast_started {
            if let Some(channel_actor) = self.channels.get(&channel_id).cloned() {
                let _ = call_t!(
                    channel_actor,
                    |reply| ChannelActorMessage::Command(ChannelCommand::FundingTxSigned(
                        funding_tx.clone(),
                        reply,
                    )),
                    PEER_CHANNEL_RESPONSE_TIMEOUT
                );
            }
        }
        // Keep funding inputs out of `live_cells_exclusion_map` before broadcasting.
        let _ = self
            .chain_actor
            .send_message(CkbChainMessage::AddFundingTx(funding_tx.clone().into()));
        // Durably mark broadcast_started so StopReason::Abandon is permanently forbidden.
        if !record.broadcast_started || !record.broadcast_authorized {
            let mut updated = record.clone();
            updated.broadcast_authorized = true;
            updated.broadcast_started = true;
            self.store.insert_pre_broadcast_jit(updated);
        }
        let tx_view = funding_tx.clone().into_view();
        let tx_hash: Hash256 = tx_view.hash().into();
        let Some(outpoint) = tx_view.output_pts_iter().next() else {
            warn!(
                channel_id = ?channel_id,
                "Cannot broadcast authorized pre-broadcast JIT funding tx: no outputs"
            );
            return;
        };
        let witnesses: Vec<_> = tx_view
            .witnesses()
            .into_iter()
            .map(|w| w.unpack())
            .collect();
        let watched_inputs: Vec<OutPoint> = tx_view.input_pts_iter().collect();
        let only_abort_on_input_spent = self.only_abort_funding_on_input_spent(&channel_id);
        if let Err(err) = self
            .trace_tx(
                tx_hash,
                InFlightCkbTxKind::Funding(channel_id),
                watched_inputs,
                only_abort_on_input_spent,
            )
            .await
        {
            warn!(
                channel_id = ?channel_id,
                %err,
                "Failed to trace authorized pre-broadcast JIT funding tx"
            );
        }
        self.on_funding_transaction_pending(channel_id, funding_tx, outpoint)
            .await;
        let msg = FiberMessageWithTarget::new(
            record.peer,
            FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxSignatures(TxSignatures {
                channel_id,
                witnesses,
            })),
        );
        let _ = self.network.send_message(FiberActorMessage::new_command(
            FiberActorCommand::SendFiberMessage(msg),
        ));
    }

    async fn abandon_pre_broadcast_jit_channel(
        &mut self,
        channel_id: Hash256,
    ) -> PreBroadcastAbandonOutcome {
        if self
            .store
            .get_pre_broadcast_jit(&channel_id)
            .is_some_and(|r| r.broadcast_authorized || r.broadcast_started)
        {
            warn!(
                channel_id = ?channel_id,
                "Refusing to abandon pre-broadcast JIT channel after broadcast authorization"
            );
            return PreBroadcastAbandonOutcome::Forbidden;
        }
        if let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) {
            if channel_actor_state.funding_tx_confirmed_at.is_some() {
                warn!(
                    channel_id = ?channel_id,
                    "Refusing to abandon pre-broadcast JIT channel whose funding tx is already confirmed"
                );
                return PreBroadcastAbandonOutcome::Forbidden;
            }
        }
        if let Some(channel) = self.channels.get(&channel_id).cloned() {
            match call_t!(
                channel,
                |reply| ChannelActorMessage::Command(ChannelCommand::AbandonPreBroadcastJit(reply)),
                PEER_CHANNEL_RESPONSE_TIMEOUT
            ) {
                Ok(Ok(true)) => PreBroadcastAbandonOutcome::Abandoned,
                Ok(Ok(false)) => PreBroadcastAbandonOutcome::Forbidden,
                Ok(Err(err)) => {
                    warn!(
                        channel_id = ?channel_id,
                        %err,
                        "AbandonPreBroadcastJit returned error; checking durable authorization evidence"
                    );
                    if self
                        .store
                        .get_pre_broadcast_jit(&channel_id)
                        .is_some_and(|r| {
                            r.broadcast_authorized
                                || r.broadcast_started
                                || self.pre_broadcast_has_valid_preimage(r.payment_hash, channel_id)
                        })
                        || self
                            .store
                            .get_channel_actor_state(&channel_id)
                            .is_some_and(|ch| ch.funding_tx_confirmed_at.is_some())
                    {
                        PreBroadcastAbandonOutcome::Forbidden
                    } else {
                        PreBroadcastAbandonOutcome::Unknown
                    }
                }
                Err(err) => {
                    warn!(
                        channel_id = ?channel_id,
                        %err,
                        "Failed to reach channel actor for AbandonPreBroadcastJit; checking durable authorization evidence"
                    );
                    if self
                        .store
                        .get_pre_broadcast_jit(&channel_id)
                        .is_some_and(|r| {
                            r.broadcast_authorized
                                || r.broadcast_started
                                || self.pre_broadcast_has_valid_preimage(r.payment_hash, channel_id)
                        })
                        || self
                            .store
                            .get_channel_actor_state(&channel_id)
                            .is_some_and(|ch| ch.funding_tx_confirmed_at.is_some())
                    {
                        PreBroadcastAbandonOutcome::Forbidden
                    } else {
                        PreBroadcastAbandonOutcome::Unknown
                    }
                }
            }
        } else if let Some(channel_actor_state) = self.store.get_channel_actor_state(&channel_id) {
            if self
                .store
                .get_pre_broadcast_jit(&channel_id)
                .is_some_and(|r| self.pre_broadcast_has_valid_preimage(r.payment_hash, channel_id))
            {
                return PreBroadcastAbandonOutcome::Forbidden;
            }
            if let Some(funding_tx) = channel_actor_state.funding_tx.as_ref() {
                let _ = self
                    .chain_actor
                    .send_message(CkbChainMessage::RemoveFundingTx(
                        funding_tx.calc_tx_hash().into(),
                    ));
            }
            let signing_update = self.signing_events.prepare_removed(channel_id);
            self.store.delete_channel_actor_state(&channel_id);
            signing_update.publish();
            let _ = self
                .network
                .send_message(FiberActorMessage::new_notification(
                    NetworkServiceEvent::ChannelAbandon(channel_id),
                ));
            PreBroadcastAbandonOutcome::Abandoned
        } else {
            PreBroadcastAbandonOutcome::Abandoned
        }
    }

    fn fail_inflight_attempts_for_abandoned_channel(
        &self,
        payment_hash: Hash256,
        abandoned_outpoint: Option<&OutPoint>,
        reason: &str,
    ) {
        let session_key = PaymentSessionKey::from(payment_hash);
        let mut updated = false;
        for mut attempt in self.store.get_attempts(session_key) {
            if attempt.status.is_final() {
                continue;
            }
            let matches_abandoned = abandoned_outpoint
                .is_some_and(|op| attempt.first_hop_channel_outpoint_eq(op))
                || attempt.first_hop_channel_outpoint().is_some_and(|op| {
                    !self.outpoint_channel_map.contains_key(op)
                        && !self
                            .store
                            .get_channel_states(None)
                            .into_iter()
                            .filter_map(|(_, cid, _)| self.store.get_channel_actor_state(&cid))
                            .any(|ch| ch.get_funding_transaction_outpoint().as_ref() == Some(op))
                });
            if matches_abandoned {
                attempt.set_failed_status(reason, false);
                self.store.insert_attempt(attempt);
                updated = true;
            }
        }
        if updated {
            if let Some(actor) = self.inflight_payments.get(&session_key) {
                let _ = actor.send_message(PaymentActorMessage::TlcUpdated);
            }
        }
    }

    async fn abort_pre_broadcast_jit_record(
        &mut self,
        record: &PersistedPreBroadcastJit,
        reason: &str,
    ) -> PreBroadcastAbortOutcome {
        if record.broadcast_authorized || record.broadcast_started {
            warn!(
                channel_id = ?record.channel_id,
                "Refusing to abort pre-broadcast JIT record after broadcast authorization"
            );
            return PreBroadcastAbortOutcome::Authorized;
        }
        let abandoned_outpoint = self
            .store
            .get_channel_actor_state(&record.channel_id)
            .and_then(|ch| ch.get_funding_transaction_outpoint())
            .or_else(|| {
                self.outpoint_channel_map
                    .iter()
                    .find_map(|(op, cid)| (*cid == record.channel_id).then(|| op.clone()))
            });
        let bucket = self
            .jit
            .pre_broadcast_ip_bucket(&record.channel_id)
            .unwrap_or_else(|| IpBucket::from_opt(self.p2p_peer_ips.get(&record.peer).copied()));
        match self
            .abandon_pre_broadcast_jit_channel(record.channel_id)
            .await
        {
            PreBroadcastAbandonOutcome::Abandoned => {
                self.fail_inflight_attempts_for_abandoned_channel(
                    record.payment_hash,
                    abandoned_outpoint.as_ref(),
                    reason,
                );
            }
            PreBroadcastAbandonOutcome::Forbidden => {
                let mut updated = self
                    .store
                    .get_pre_broadcast_jit(&record.channel_id)
                    .unwrap_or_else(|| record.clone());
                let has_durable_auth = updated.broadcast_authorized
                    || updated.broadcast_started
                    || self
                        .pre_broadcast_has_valid_preimage(updated.payment_hash, updated.channel_id);
                if has_durable_auth {
                    if !updated.broadcast_authorized {
                        updated.broadcast_authorized = true;
                        self.store.insert_pre_broadcast_jit(updated.clone());
                    }
                    self.broadcast_pre_broadcast_jit_record(&updated).await;
                    return PreBroadcastAbortOutcome::Authorized;
                } else {
                    warn!(
                        channel_id = ?record.channel_id,
                        "AbandonPreBroadcastJit was refused without durable broadcast authorization evidence; retaining recovery record and retrying"
                    );
                    let (channel_id, payment_hash) = (record.channel_id, record.payment_hash);
                    self.network.send_after(Duration::from_secs(5), move || {
                        FiberActorMessage::new_command(FiberActorCommand::PreBroadcastJitTimeout(
                            channel_id,
                            payment_hash,
                        ))
                    });
                    return PreBroadcastAbortOutcome::RetryLater;
                }
            }
            PreBroadcastAbandonOutcome::Unknown => {
                warn!(
                    channel_id = ?record.channel_id,
                    "AbandonPreBroadcastJit outcome is unknown; retaining recovery record and retrying"
                );
                let (channel_id, payment_hash) = (record.channel_id, record.payment_hash);
                self.network.send_after(Duration::from_secs(5), move || {
                    FiberActorMessage::new_command(FiberActorCommand::PreBroadcastJitTimeout(
                        channel_id,
                        payment_hash,
                    ))
                });
                return PreBroadcastAbortOutcome::RetryLater;
            }
        }
        let abort = FiberMessageWithTarget::new(
            record.peer,
            FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxAbort(TxAbort {
                channel_id: record.channel_id,
                message: reason.as_bytes().to_vec(),
            })),
        );
        let _ = self.network.send_message(FiberActorMessage::new_command(
            FiberActorCommand::SendFiberMessage(abort),
        ));
        self.store.delete_pre_broadcast_jit(&record.channel_id);
        self.jit.remove_pre_broadcast(&record.channel_id);
        self.restore_carve_out_amount_if_non_final(&record.channel_id);
        self.jit.remove_carve_out(&record.channel_id);
        self.jit
            .record_open_failure_for_bucket(record.peer, bucket, now_timestamp_as_millis_u64());
        PreBroadcastAbortOutcome::Aborted
    }

    async fn abort_unbroadcast_pre_broadcast_jits_for_payment(
        &mut self,
        payment_hash: Hash256,
    ) -> PreBroadcastAbortOutcome {
        let records: Vec<PersistedPreBroadcastJit> = self
            .store
            .iter_pre_broadcast_jits()
            .into_iter()
            .filter(|record| record.payment_hash == payment_hash)
            .collect();
        let mut saw_authorized = false;
        let mut saw_retry = false;
        for mut record in records {
            if record.broadcast_authorized
                || record.broadcast_started
                || self.pre_broadcast_has_valid_preimage(record.payment_hash, record.channel_id)
            {
                if !record.broadcast_authorized {
                    record.broadcast_authorized = true;
                    self.store.insert_pre_broadcast_jit(record.clone());
                }
                self.broadcast_pre_broadcast_jit_record(&record).await;
                saw_authorized = true;
                continue;
            }
            match self
                .abort_pre_broadcast_jit_record(&record, "payment failed before preimage")
                .await
            {
                PreBroadcastAbortOutcome::Aborted => {}
                PreBroadcastAbortOutcome::Authorized => saw_authorized = true,
                PreBroadcastAbortOutcome::RetryLater => saw_retry = true,
            }
        }
        if saw_authorized {
            PreBroadcastAbortOutcome::Authorized
        } else if saw_retry {
            PreBroadcastAbortOutcome::RetryLater
        } else {
            PreBroadcastAbortOutcome::Aborted
        }
    }

    async fn handle_pre_broadcast_jit_timeout(
        &mut self,
        channel_id: Hash256,
        payment_hash: Hash256,
    ) {
        let Some(mut record) = self.store.get_pre_broadcast_jit(&channel_id) else {
            return;
        };
        if record.payment_hash != payment_hash {
            return;
        }
        if record.broadcast_authorized
            || record.broadcast_started
            || self.pre_broadcast_has_valid_preimage(payment_hash, channel_id)
        {
            info!(
                channel_id = ?channel_id,
                payment_hash = ?payment_hash,
                "Pre-broadcast JIT timeout saw persisted preimage or broadcast state; broadcasting instead of aborting"
            );
            record.broadcast_authorized = true;
            self.store.insert_pre_broadcast_jit(record.clone());
            self.broadcast_pre_broadcast_jit_record(&record).await;
            return;
        }
        info!(
            channel_id = ?channel_id,
            payment_hash = ?payment_hash,
            "Pre-broadcast JIT timed out waiting for receiver preimage; abandoning without broadcasting funding tx"
        );
        if self
            .abort_pre_broadcast_jit_record(&record, "preimage timeout")
            .await
            == PreBroadcastAbortOutcome::Aborted
        {
            self.fail_jit_payment(payment_hash, "JIT preimage timeout")
                .await;
        }
    }

    async fn watch_pre_broadcast_jit_funding(&mut self, channel_id: Hash256, outpoint: OutPoint) {
        if let Some(old) = self.pending_channels.remove(&outpoint) {
            if old != channel_id {
                panic!(
                    "Trying to associate a new channel id {:?} with the same outpoint {:?} when old channel id is {:?}. Rejecting.",
                    channel_id, outpoint, old
                );
            }
        }
        self.pending_channels.insert(outpoint.clone(), channel_id);
        if let Err(err) = self
            .trace_tx(
                outpoint.tx_hash().into(),
                InFlightCkbTxKind::Funding(channel_id),
                Vec::new(),
                true,
            )
            .await
        {
            error!(
                "Failed to watch pre-broadcast JIT funding transaction for channel {}: {}",
                channel_id, err
            );
        }
    }

    async fn replay_authorized_pre_broadcast_tx_signatures(&self, peer_pubkey: Pubkey) {
        for record in self.store.iter_pre_broadcast_jits() {
            if record.peer != peer_pubkey || !record.broadcast_authorized {
                continue;
            }
            if !record.broadcast_started {
                let _ = self.network.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::BroadcastPreBroadcastJit(record.channel_id),
                ));
                continue;
            }
            let Some(channel) = self.store.get_channel_actor_state(&record.channel_id) else {
                continue;
            };
            if channel.funding_tx_confirmed_at.is_some()
                || matches!(channel.state, ChannelState::Closed(_))
            {
                continue;
            }
            let Some(ref funding_tx) = channel.funding_tx else {
                continue;
            };
            if !self.is_funding_tx_witnesses_complete(funding_tx).await {
                let _ = self.network.send_message(FiberActorMessage::new_command(
                    FiberActorCommand::BroadcastPreBroadcastJit(record.channel_id),
                ));
                continue;
            }
            let witnesses: Vec<Vec<u8>> = funding_tx
                .witnesses()
                .into_iter()
                .map(|w| w.unpack())
                .collect();
            let msg = FiberMessageWithTarget::new(
                peer_pubkey,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxSignatures(
                    TxSignatures {
                        channel_id: record.channel_id,
                        witnesses,
                    },
                )),
            );
            let _ = self.network.send_message(FiberActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(msg),
            ));
        }
    }

    async fn recover_pre_broadcast_jits(&mut self) {
        let records = self.store.iter_pre_broadcast_jits();
        for mut record in records {
            let has_preimage =
                self.pre_broadcast_has_valid_preimage(record.payment_hash, record.channel_id);
            if record.broadcast_authorized || record.broadcast_started || has_preimage {
                if !record.broadcast_authorized {
                    record.broadcast_authorized = true;
                    self.store.insert_pre_broadcast_jit(record.clone());
                }
                let channel_active = self
                    .store
                    .get_channel_actor_state(&record.channel_id)
                    .is_some_and(|ch| {
                        ch.funding_tx_confirmed_at.is_none()
                            && !matches!(ch.state, ChannelState::Closed(_))
                    });
                if channel_active {
                    let bucket = IpBucket::from_opt(self.p2p_peer_ips.get(&record.peer).copied());
                    self.jit.record_pre_broadcast(
                        record.channel_id,
                        record.peer,
                        record.payment_hash,
                        record.reserve_ckb,
                        bucket,
                    );
                }
                info!(
                    channel_id = ?record.channel_id,
                    payment_hash = ?record.payment_hash,
                    "Recovering authorized pre-broadcast JIT channel by re-broadcasting funding tx"
                );
                self.broadcast_pre_broadcast_jit_record(&record).await;
            } else {
                info!(
                    channel_id = ?record.channel_id,
                    payment_hash = ?record.payment_hash,
                    "Recovering unauthorized pre-broadcast JIT channel by abandoning without broadcast"
                );
                if self
                    .abort_pre_broadcast_jit_record(&record, "node restarted before preimage")
                    .await
                    == PreBroadcastAbortOutcome::Aborted
                {
                    self.fail_jit_payment(
                        record.payment_hash,
                        "JIT pre-broadcast aborted on restart",
                    )
                    .await;
                }
            }
        }
    }

    fn jit_open_can_abandon(&self, channel_id: Hash256) -> bool {
        if channel_id == Hash256::default() {
            return true;
        }
        let Some(channel) = self.store.get_channel_actor_state(&channel_id) else {
            return self.channels.contains_key(&channel_id);
        };
        if channel.has_submitted_local_external_funding()
            || channel.funding_tx_confirmed_at.is_some()
        {
            return false;
        }
        if let Some(pb) = self.store.get_pre_broadcast_jit(&channel_id) {
            return !pb.broadcast_authorized && !pb.broadcast_started;
        }
        match channel.state {
            ChannelState::ChannelReady
            | ChannelState::Stale
            | ChannelState::ShuttingDown(_)
            | ChannelState::Closed(_)
            | ChannelState::AwaitingChannelReady(_) => false,
            ChannelState::AwaitingTxSignatures(flags)
                if flags.contains(AwaitingTxSignaturesFlags::OUR_TX_SIGNATURES_SENT) =>
            {
                false
            }
            _ => true,
        }
    }

    async fn on_jit_peer_disconnected(&mut self, pubkey: Pubkey, disconnected_bucket: IpBucket) {
        self.jit.clear_offline_hold_waking_for_peer(&pubkey);
        if self.jit.clear_session(pubkey) {
            debug_event!(self.network, "JitChannelUnregistered");
        }
        if let Some(channel_id) = self.jit.open_id(&pubkey) {
            if !self.jit_open_can_abandon(channel_id) {
                debug!("JIT channel {channel_id:?} stayed open after {pubkey:?} disconnected");
                let queued = self.jit.take_queued(&pubkey);
                for payment_hash in queued {
                    Box::pin(self.fail_jit_payment_inner(
                        payment_hash,
                        "peer disconnected during JIT channel open",
                        TlcErrorCode::TemporaryNodeFailure,
                        false,
                    ))
                    .await;
                }
                self.jit.unschedule_pump(&pubkey);
                self.persist_jit();
                return;
            }
        }
        let open_bucket = self
            .jit
            .open_ip_bucket(&pubkey)
            .unwrap_or(disconnected_bucket);
        let (channel_id, payments) = self.jit.take_peer(&pubkey);
        let restore_payment = payments.first().copied();
        let will_abort_pre_broadcast = channel_id.is_some_and(|cid| {
            self.store
                .get_pre_broadcast_jit(&cid)
                .is_some_and(|r| !r.broadcast_authorized && !r.broadcast_started)
        });
        if channel_id.is_some() && !will_abort_pre_broadcast {
            self.jit.record_open_failure_for_bucket(
                pubkey,
                open_bucket,
                now_timestamp_as_millis_u64(),
            );
        }
        for payment_hash in payments {
            Box::pin(self.fail_jit_payment_inner(
                payment_hash,
                "peer disconnected during JIT channel open",
                TlcErrorCode::TemporaryNodeFailure,
                false,
            ))
            .await;
        }
        if let Some(channel_id) = channel_id {
            self.abandon_idle_jit_opens(
                restore_payment.map(|payment| (pubkey, open_bucket, payment)),
                vec![channel_id],
            )
            .await;
        }
        self.persist_jit();
    }
}
