use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use biscuit_auth::{macros::biscuit, Algorithm, KeyPair, PrivateKey};
use ckb_sdk::rpc::ckb_indexer::{ScriptType, SearchKey, SearchMode};
use ckb_types::core::tx_pool::TxStatus;
use ckb_types::core::TransactionBuilder;
use ckb_types::packed::{Bytes, CellOutput, OutPoint};
use ckb_types::prelude::*;
use fiber_store::migration::{LATEST_DB_VERSION, MIGRATION_VERSION_KEY};
use fiber_store::StorageBackend;
use fnn::cch::{
    CchActor, CchArgs, CchConfig, CchError, CchMessage, CchOrderEvent, CchOrderStateMachine,
    CchOrderStore, CchTrackingEvent, InvoiceSource, LndInvoiceStream, LndInvoicesRpcClient,
    LndPaymentStream, LndRouterRpcClient, ReceiveBTC, SendBTC,
};
use fnn::ckb::{
    CkbTxTracer, CkbTxTracingActor, CkbTxTracingArguments, CkbTxTracingMask, CkbTxTracingMessage,
    LiveCellsExclusionMap,
};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::gossip::GossipMessageStore;
use fnn::fiber::network::{get_chain_hash, PeerDisconnectReason, PublicNetworkCommand};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::types::{BroadcastMessageWithTimestamp, Cursor};
use fnn::fiber::{
    ChannelState, FiberActorCommand, Hash256, NetworkActorMessage, PaymentStatus, Privkey, Pubkey,
};
use fnn::fiber_types::schema::{
    payment_hash_channel_id_key, CHANNEL_PAYMENT_HASHES_PREFIX, PAYMENT_HASH_CHANNEL_ID_PREFIX,
};
use fnn::fiber_types::{
    AnnouncedNodeName, CchInvoice, CchOrder, CchOrderStatus, CchReceiveBtcOrderCreation,
    FeatureVector, HashAlgorithm, NodeAnnouncement, NodeId, UdtCfgInfos,
};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::lsp::{LspServiceMessage, TenantId, TenantSubscriptionContext};
use fnn::rpc::biscuit::{BiscuitAuth, TenantTokenEpochs};
use fnn::rpc::middleware::RpcAuthorization;
use fnn::rpc::pubsub::register_pub_sub_rpc;
use fnn::rpc::subscription::SubscriptionRpcServerImpl;
use fnn::simulation::{
    self, build_simulated_bolt11_invoice, futures_mpsc, lnd_invoicesrpc, lnd_lnrpc, lnd_routerrpc,
    tonic, Bolt11Invoice, ByteRateLimitConfig, CancellationToken, ChannelUpdateLimiter,
    ChannelUpdateLimiterKey, ChannelUpdateRateLimitConfig, GetBroadcastMessagesResult,
    GossipBanConfig, GossipConfig, GossipMessage, GossipPolicyConfig, GossipPolicyState,
    GossipService, GossipViolation, SimulatedGossipHandle, SimulatedGossipTransport, TaskTracker,
    TentacleSessionId,
};
use fnn::store::actor::{StoreActor, StoreActorInitializationParameter, StoreActorMessage};
use fnn::store::store_impl::{StoreChange, StoreChangePort};
use fnn::store::{open_store_with_migration, Store};
use jsonrpsee::RpcModule;
use ractor::{Actor, ActorProcessingErr, ActorRef};
use secp256k1::SECP256K1;

use crate::chain::SimulatedChain;
use crate::sqlite_vfs::SimulatedDisk;

use super::{receive, Driver};

struct NoopSupervisor;

#[async_trait::async_trait]
impl Actor for NoopSupervisor {
    type Msg = ();
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> std::result::Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        _message: Self::Msg,
        _state: &mut Self::State,
    ) -> std::result::Result<(), ActorProcessingErr> {
        Ok(())
    }
}

struct DisconnectProbeActor {
    disconnects: Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>,
}

#[async_trait::async_trait]
impl Actor for DisconnectProbeActor {
    type Msg = NetworkActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> std::result::Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        _state: &mut Self::State,
    ) -> std::result::Result<(), ActorProcessingErr> {
        if let NetworkActorMessage::PublicCommand(PublicNetworkCommand::DisconnectPeer(
            peer,
            reason,
            reply,
        )) = message
        {
            self.disconnects.lock().unwrap().push((peer, reason));
            if let Some(reply) = reply {
                let _ = reply.send(Ok(()));
            }
        }
        Ok(())
    }
}

struct SimGossipTransport {
    local: Pubkey,
    routes: Arc<Mutex<BTreeMap<usize, (Pubkey, SimulatedGossipHandle)>>>,
}

impl SimulatedGossipTransport for SimGossipTransport {
    fn send_gossip(
        &self,
        session_id: TentacleSessionId,
        message: GossipMessage,
    ) -> fnn::Result<()> {
        let target = self
            .routes
            .lock()
            .unwrap()
            .get(&session_id.value())
            .cloned();
        if let Some((_remote_pk, handle)) = target {
            let _ = handle.receive_message(self.local, message);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct SimLndInvoice {
    hash: Hash256,
    value_msat: i64,
    cltv_expiry: u64,
    payment_request: String,
    state: lnd_lnrpc::invoice::InvoiceState,
}

impl SimLndInvoice {
    fn to_proto(&self) -> lnd_lnrpc::Invoice {
        lnd_lnrpc::Invoice {
            r_hash: self.hash.as_ref().to_vec(),
            value_msat: self.value_msat,
            cltv_expiry: self.cltv_expiry,
            payment_request: self.payment_request.clone(),
            state: self.state as i32,
            ..Default::default()
        }
    }
}

type InvoiceTx =
    futures_mpsc::UnboundedSender<std::result::Result<lnd_lnrpc::Invoice, tonic::Status>>;
type PaymentTx =
    futures_mpsc::UnboundedSender<std::result::Result<lnd_lnrpc::Payment, tonic::Status>>;

#[derive(Default)]
struct SimLndState {
    invoices: BTreeMap<Hash256, SimLndInvoice>,
    invoice_subscribers: BTreeMap<Hash256, Vec<InvoiceTx>>,
    payment_subscribers: BTreeMap<Hash256, Vec<PaymentTx>>,
    settled_preimages: BTreeMap<Hash256, Hash256>,
    cancelled: BTreeSet<Hash256>,
    tracked_invoices: BTreeSet<Hash256>,
    tracked_payments: BTreeSet<Hash256>,
    sent_payments: Vec<(Hash256, i32, i64)>,
    add_hold_invoice_gate: Option<Arc<tokio::sync::Notify>>,
    add_hold_invoice_entered: Option<Arc<tokio::sync::Notify>>,
    /// Deterministic virtual tick counter for delayed/reordered LND stream delivery.
    current_tick: u64,
    /// When true, ready events flushed on the same tick are delivered in reverse order
    /// (simulating out-of-order async gRPC stream notifications).
    reorder_events: bool,
    /// Per-payment-hash deterministic delay (in ticks) for `subscribe_single_invoice` events.
    invoice_delay_ticks: BTreeMap<Hash256, u64>,
    /// Per-payment-hash deterministic delay (in ticks) for `track_payment_v2` events.
    payment_delay_ticks: BTreeMap<Hash256, u64>,
    /// Queued `(deliver_at_tick, payment_hash, invoice_proto)` notifications.
    queued_invoice_events: Vec<(u64, Hash256, lnd_lnrpc::Invoice)>,
    /// Queued `(deliver_at_tick, payment_hash, payment_proto)` notifications.
    queued_payment_events: Vec<(u64, Hash256, lnd_lnrpc::Payment)>,
    /// Latest simulated LND payment state per hash for late `track_payment_v2` subscribers.
    last_payment_updates: BTreeMap<Hash256, lnd_lnrpc::Payment>,
    /// One-shot simulated `tonic::Status::unavailable` fault on `track_payment_v2`.
    fail_next_track_payment: Option<String>,
    /// One-shot simulated ambiguous `add_hold_invoice` error AFTER committing the LND invoice
    /// (exercises `CchActor::create_or_recover_lnd_invoice` via `lookup_invoice`).
    fail_next_add_hold_invoice_after_commit: Option<String>,
    /// One-shot simulated `tonic::Status` error on `send_payment_v2`.
    fail_next_send_payment: Option<tonic::Status>,
    /// Count of simulated LND RPC faults injected.
    rpc_faults_injected: u64,
}

impl SimLndState {
    fn broadcast_invoice_update(&mut self, payment_hash: Hash256, proto: lnd_lnrpc::Invoice) {
        let delay = self
            .invoice_delay_ticks
            .get(&payment_hash)
            .copied()
            .unwrap_or(0);
        if delay > 0 {
            self.queued_invoice_events.push((
                self.current_tick.saturating_add(delay),
                payment_hash,
                proto,
            ));
            return;
        }
        self.deliver_invoice_now(payment_hash, proto);
    }

    fn deliver_invoice_now(&mut self, payment_hash: Hash256, proto: lnd_lnrpc::Invoice) {
        if let Some(subs) = self.invoice_subscribers.get_mut(&payment_hash) {
            subs.retain(|tx| tx.unbounded_send(Ok(proto.clone())).is_ok());
        }
    }

    fn broadcast_payment_update(&mut self, payment_hash: Hash256, proto: lnd_lnrpc::Payment) {
        self.last_payment_updates
            .insert(payment_hash, proto.clone());
        let delay = self
            .payment_delay_ticks
            .get(&payment_hash)
            .copied()
            .unwrap_or(0);
        if delay > 0 {
            self.queued_payment_events.push((
                self.current_tick.saturating_add(delay),
                payment_hash,
                proto,
            ));
            return;
        }
        self.deliver_payment_now(payment_hash, proto);
    }

    fn deliver_payment_now(&mut self, payment_hash: Hash256, proto: lnd_lnrpc::Payment) {
        if let Some(subs) = self.payment_subscribers.get_mut(&payment_hash) {
            subs.retain(|tx| tx.unbounded_send(Ok(proto.clone())).is_ok());
        }
    }
}

struct SimLndBackend {
    currency: Currency,
    state: Mutex<SimLndState>,
}

impl SimLndBackend {
    fn new(currency: Currency) -> Self {
        Self {
            currency,
            state: Mutex::new(SimLndState::default()),
        }
    }

    fn arm_fail_next_track_payment(&self, message: impl Into<String>) {
        self.state.lock().unwrap().fail_next_track_payment = Some(message.into());
    }

    fn arm_fail_next_send_payment(&self, status: tonic::Status) {
        self.state.lock().unwrap().fail_next_send_payment = Some(status);
    }

    fn rpc_faults_injected(&self) -> u64 {
        self.state.lock().unwrap().rpc_faults_injected
    }

    fn accept_invoice(&self, payment_hash: Hash256) {
        let mut state = self.state.lock().unwrap();
        let proto = state.invoices.get_mut(&payment_hash).map(|inv| {
            inv.state = lnd_lnrpc::invoice::InvoiceState::Accepted;
            inv.to_proto()
        });
        if let Some(proto) = proto {
            state.broadcast_invoice_update(payment_hash, proto);
        }
    }

    /// Transition an invoice to `Accepted` on LND WITHOUT broadcasting a stream event yet,
    /// simulating a delayed/missed subscription event while `lookup_invoice_v2` sees `Accepted`.
    fn accept_invoice_silently(&self, payment_hash: Hash256) {
        let mut state = self.state.lock().unwrap();
        if let Some(inv) = state.invoices.get_mut(&payment_hash) {
            inv.state = lnd_lnrpc::invoice::InvoiceState::Accepted;
        }
    }

    /// Transition an invoice to `Canceled` on LND WITHOUT broadcasting a stream event,
    /// simulating a stale unpaid reservation that LND reconciliation (`lookup_invoice_v2`) can reclaim.
    fn cancel_invoice_silently(&self, payment_hash: Hash256) {
        let mut state = self.state.lock().unwrap();
        if let Some(inv) = state.invoices.get_mut(&payment_hash) {
            inv.state = lnd_lnrpc::invoice::InvoiceState::Canceled;
        }
    }

    /// Pre-seed an `Accepted` LND hold invoice (e.g., to test creation-intent recovery when LND
    /// already accepted the invoice before `CchActor` crashed and restarted).
    fn insert_accepted_invoice(&self, payment_hash: Hash256, value_msat: i64, cltv_expiry: u64) {
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let payment_request = build_simulated_bolt11_invoice(
            self.currency,
            payment_hash,
            value_msat as u64,
            cltv_expiry,
            72 * 3600,
            now_secs,
        );
        let mut state = self.state.lock().unwrap();
        state.invoices.insert(
            payment_hash,
            SimLndInvoice {
                hash: payment_hash,
                value_msat,
                cltv_expiry,
                payment_request,
                state: lnd_lnrpc::invoice::InvoiceState::Accepted,
            },
        );
    }

    fn settled_preimage(&self, payment_hash: &Hash256) -> Option<Hash256> {
        self.state
            .lock()
            .unwrap()
            .settled_preimages
            .get(payment_hash)
            .copied()
    }

    fn invoice_state(&self, payment_hash: &Hash256) -> Option<lnd_lnrpc::invoice::InvoiceState> {
        self.state
            .lock()
            .unwrap()
            .invoices
            .get(payment_hash)
            .map(|invoice| invoice.state)
    }

    fn was_cancelled(&self, payment_hash: &Hash256) -> bool {
        self.state.lock().unwrap().cancelled.contains(payment_hash)
    }

    fn sent_payments(&self) -> Vec<(Hash256, i32, i64)> {
        self.state.lock().unwrap().sent_payments.clone()
    }

    fn set_add_hold_invoice_gate(
        &self,
        gate: Option<Arc<tokio::sync::Notify>>,
        entered: Option<Arc<tokio::sync::Notify>>,
    ) {
        let mut state = self.state.lock().unwrap();
        state.add_hold_invoice_gate = gate;
        state.add_hold_invoice_entered = entered;
    }

    fn has_active_invoice_subscriber(&self, payment_hash: &Hash256) -> bool {
        self.state
            .lock()
            .unwrap()
            .invoice_subscribers
            .get(payment_hash)
            .is_some_and(|subs| subs.iter().any(|tx| !tx.is_closed()))
    }

    /// Configure a deterministic delay (in ticks) for `subscribe_single_invoice` stream events
    /// belonging to `payment_hash`.
    fn set_invoice_delay(&self, payment_hash: Hash256, delay_ticks: u64) {
        let mut state = self.state.lock().unwrap();
        if delay_ticks == 0 {
            state.invoice_delay_ticks.remove(&payment_hash);
        } else {
            state.invoice_delay_ticks.insert(payment_hash, delay_ticks);
        }
    }

    /// Configure a deterministic delay (in ticks) for `track_payment_v2` stream events
    /// belonging to `payment_hash`.
    fn set_payment_delay(&self, payment_hash: Hash256, delay_ticks: u64) {
        let mut state = self.state.lock().unwrap();
        if delay_ticks == 0 {
            state.payment_delay_ticks.remove(&payment_hash);
        } else {
            state.payment_delay_ticks.insert(payment_hash, delay_ticks);
        }
    }

    /// Toggle deterministic out-of-order delivery for ready queued stream events.
    fn set_reorder_events(&self, reorder: bool) {
        self.state.lock().unwrap().reorder_events = reorder;
    }

    /// Emit a simulated `track_payment_v2` status update (subject to configured delay/reordering).
    fn emit_payment_update(
        &self,
        payment_hash: Hash256,
        status: lnd_lnrpc::payment::PaymentStatus,
        preimage: Option<Hash256>,
    ) {
        let proto = lnd_lnrpc::Payment {
            payment_hash: hex::encode(payment_hash.as_ref()),
            payment_preimage: preimage
                .map(|p| hex::encode(p.as_ref()))
                .unwrap_or_default(),
            status: status as i32,
            ..Default::default()
        };
        self.state
            .lock()
            .unwrap()
            .broadcast_payment_update(payment_hash, proto);
    }

    /// Advance the deterministic LND stream queue by one tick and flush all ready invoice/payment
    /// notifications (reversing ready batches when `reorder_events` is enabled).
    fn tick_events(&self) -> usize {
        let mut state = self.state.lock().unwrap();
        state.current_tick = state.current_tick.saturating_add(1);
        let now = state.current_tick;
        let reorder = state.reorder_events;

        let mut ready_invoices = Vec::new();
        let mut remaining_invoices = Vec::new();
        for ev in state.queued_invoice_events.drain(..) {
            if ev.0 <= now {
                ready_invoices.push(ev);
            } else {
                remaining_invoices.push(ev);
            }
        }
        state.queued_invoice_events = remaining_invoices;
        if reorder {
            ready_invoices.reverse();
        }
        let mut delivered = ready_invoices.len();
        for (_, hash, proto) in ready_invoices {
            state.deliver_invoice_now(hash, proto);
        }

        let mut ready_payments = Vec::new();
        let mut remaining_payments = Vec::new();
        for ev in state.queued_payment_events.drain(..) {
            if ev.0 <= now {
                ready_payments.push(ev);
            } else {
                remaining_payments.push(ev);
            }
        }
        state.queued_payment_events = remaining_payments;
        if reorder {
            ready_payments.reverse();
        }
        delivered += ready_payments.len();
        for (_, hash, proto) in ready_payments {
            state.deliver_payment_now(hash, proto);
        }
        delivered
    }

    /// Number of stream notifications currently held in the deterministic delay/reorder queue.
    fn pending_event_count(&self) -> usize {
        let state = self.state.lock().unwrap();
        state.queued_invoice_events.len() + state.queued_payment_events.len()
    }

    fn has_payment_subscriber(&self, payment_hash: &Hash256) -> bool {
        self.state
            .lock()
            .unwrap()
            .payment_subscribers
            .get(payment_hash)
            .is_some_and(|subs| !subs.is_empty())
    }

    fn has_active_payment_subscriber(&self, payment_hash: &Hash256) -> bool {
        self.state
            .lock()
            .unwrap()
            .payment_subscribers
            .get(payment_hash)
            .is_some_and(|subs| subs.iter().any(|tx| !tx.is_closed()))
    }
}

#[async_trait::async_trait]
impl LndInvoicesRpcClient for SimLndBackend {
    async fn lookup_invoice_v2(
        &self,
        request: lnd_invoicesrpc::LookupInvoiceMsg,
    ) -> std::result::Result<lnd_lnrpc::Invoice, tonic::Status> {
        let hash_bytes = match request.invoice_ref {
            Some(lnd_invoicesrpc::lookup_invoice_msg::InvoiceRef::PaymentHash(bytes)) => bytes,
            _ => return Err(tonic::Status::invalid_argument("missing payment_hash")),
        };
        let hash_arr: [u8; 32] = hash_bytes
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("invalid payment_hash length"))?;
        let payment_hash = Hash256::from(hash_arr);
        let state = self.state.lock().unwrap();
        state
            .invoices
            .get(&payment_hash)
            .map(SimLndInvoice::to_proto)
            .ok_or_else(|| tonic::Status::not_found("invoice not found"))
    }

    async fn add_hold_invoice(
        &self,
        request: lnd_invoicesrpc::AddHoldInvoiceRequest,
    ) -> std::result::Result<lnd_invoicesrpc::AddHoldInvoiceResp, tonic::Status> {
        let (gate, entered) = {
            let state = self.state.lock().unwrap();
            (
                state.add_hold_invoice_gate.clone(),
                state.add_hold_invoice_entered.clone(),
            )
        };
        if let Some(entered) = entered {
            entered.notify_waiters();
        }
        if let Some(gate) = gate {
            gate.notified().await;
        }
        let hash_bytes: [u8; 32] = request
            .hash
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("invalid payment hash length"))?;
        let payment_hash = Hash256::from(hash_bytes);
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let payment_request = build_simulated_bolt11_invoice(
            self.currency,
            payment_hash,
            request.value_msat as u64,
            request.cltv_expiry,
            request.expiry.max(60) as u64,
            now_secs,
        );
        let mut state = self.state.lock().unwrap();
        state.invoices.insert(
            payment_hash,
            SimLndInvoice {
                hash: payment_hash,
                value_msat: request.value_msat,
                cltv_expiry: request.cltv_expiry,
                payment_request: payment_request.clone(),
                state: lnd_lnrpc::invoice::InvoiceState::Open,
            },
        );
        if let Some(msg) = state.fail_next_add_hold_invoice_after_commit.take() {
            state.rpc_faults_injected += 1;
            return Err(tonic::Status::unavailable(msg));
        }
        Ok(lnd_invoicesrpc::AddHoldInvoiceResp {
            payment_request,
            ..Default::default()
        })
    }

    async fn settle_invoice(
        &self,
        request: lnd_invoicesrpc::SettleInvoiceMsg,
    ) -> std::result::Result<lnd_invoicesrpc::SettleInvoiceResp, tonic::Status> {
        let preimage_arr: [u8; 32] = request
            .preimage
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("invalid preimage length"))?;
        let preimage = Hash256::from(preimage_arr);
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let mut state = self.state.lock().unwrap();
        let proto = state.invoices.get_mut(&payment_hash).map(|inv| {
            inv.state = lnd_lnrpc::invoice::InvoiceState::Settled;
            inv.to_proto()
        });
        state.settled_preimages.insert(payment_hash, preimage);
        if let Some(proto) = proto {
            state.broadcast_invoice_update(payment_hash, proto);
        }
        Ok(lnd_invoicesrpc::SettleInvoiceResp {})
    }

    async fn cancel_invoice(
        &self,
        request: lnd_invoicesrpc::CancelInvoiceMsg,
    ) -> std::result::Result<lnd_invoicesrpc::CancelInvoiceResp, tonic::Status> {
        let hash_arr: [u8; 32] = request
            .payment_hash
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("invalid payment_hash length"))?;
        let payment_hash = Hash256::from(hash_arr);
        let mut state = self.state.lock().unwrap();
        let proto = state.invoices.get_mut(&payment_hash).map(|inv| {
            inv.state = lnd_lnrpc::invoice::InvoiceState::Canceled;
            inv.to_proto()
        });
        state.cancelled.insert(payment_hash);
        if let Some(proto) = proto {
            state.broadcast_invoice_update(payment_hash, proto);
        }
        Ok(lnd_invoicesrpc::CancelInvoiceResp {})
    }

    async fn subscribe_single_invoice(
        &self,
        request: lnd_invoicesrpc::SubscribeSingleInvoiceRequest,
    ) -> std::result::Result<LndInvoiceStream, tonic::Status> {
        let hash_arr: [u8; 32] = request
            .r_hash
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("invalid r_hash length"))?;
        let payment_hash = Hash256::from(hash_arr);
        let (tx, rx) = futures_mpsc::unbounded();
        let mut state = self.state.lock().unwrap();
        state.tracked_invoices.insert(payment_hash);
        if let Some(inv) = state.invoices.get(&payment_hash) {
            let proto = inv.to_proto();
            let delay = state
                .invoice_delay_ticks
                .get(&payment_hash)
                .copied()
                .unwrap_or(0);
            if delay > 0 {
                let deliver_at = state.current_tick.saturating_add(delay);
                state
                    .queued_invoice_events
                    .push((deliver_at, payment_hash, proto));
            } else {
                let _ = tx.unbounded_send(Ok(proto));
            }
        }
        state
            .invoice_subscribers
            .entry(payment_hash)
            .or_default()
            .push(tx);
        Ok(Box::pin(rx))
    }
}

#[async_trait::async_trait]
impl LndRouterRpcClient for SimLndBackend {
    async fn send_payment_v2(
        &self,
        request: lnd_routerrpc::SendPaymentRequest,
    ) -> std::result::Result<LndPaymentStream, tonic::Status> {
        let invoice: Bolt11Invoice = request
            .payment_request
            .parse()
            .map_err(|e| tonic::Status::invalid_argument(format!("invalid bolt11: {e}")))?;
        let payment_hash = Hash256::from(*invoice.payment_hash());
        let mut state = self.state.lock().unwrap();
        if let Some(status) = state.fail_next_send_payment.take() {
            state.rpc_faults_injected = state.rpc_faults_injected.saturating_add(1);
            return Err(status);
        }
        state
            .sent_payments
            .push((payment_hash, request.cltv_limit, request.fee_limit_sat));
        let (tx, rx) = futures_mpsc::unbounded();
        let _ = tx.unbounded_send(Ok(lnd_lnrpc::Payment {
            payment_hash: hex::encode(payment_hash.as_ref()),
            status: lnd_lnrpc::payment::PaymentStatus::InFlight as i32,
            ..Default::default()
        }));
        Ok(Box::pin(rx))
    }

    async fn track_payment_v2(
        &self,
        request: lnd_routerrpc::TrackPaymentRequest,
    ) -> std::result::Result<LndPaymentStream, tonic::Status> {
        let hash_arr: [u8; 32] = request
            .payment_hash
            .as_slice()
            .try_into()
            .map_err(|_| tonic::Status::invalid_argument("invalid payment_hash length"))?;
        let payment_hash = Hash256::from(hash_arr);
        let (tx, rx) = futures_mpsc::unbounded();
        let mut state = self.state.lock().unwrap();
        if let Some(msg) = state.fail_next_track_payment.take() {
            state.rpc_faults_injected = state.rpc_faults_injected.saturating_add(1);
            return Err(tonic::Status::unavailable(msg));
        }
        state.tracked_payments.insert(payment_hash);
        if let Some(pay) = state.last_payment_updates.get(&payment_hash).cloned() {
            let delay = state
                .payment_delay_ticks
                .get(&payment_hash)
                .copied()
                .unwrap_or(0);
            if delay > 0 {
                let deliver_at = state.current_tick.saturating_add(delay);
                state
                    .queued_payment_events
                    .push((deliver_at, payment_hash, pay));
            } else {
                let _ = tx.unbounded_send(Ok(pay));
            }
        }
        state
            .payment_subscribers
            .entry(payment_hash)
            .or_default()
            .push(tx);
        Ok(Box::pin(rx))
    }
}

struct StubTenantLspActor {
    expected_tenant: TenantId,
    store: Store,
    node_id: NodeId,
}

#[async_trait::async_trait]
impl Actor for StubTenantLspActor {
    type Msg = LspServiceMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> std::result::Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        _state: &mut Self::State,
    ) -> std::result::Result<(), ActorProcessingErr> {
        if let LspServiceMessage::GetTenantSubscriptionContext(tenant_id, reply) = message {
            if tenant_id == self.expected_tenant {
                let _ = reply.send(Ok(TenantSubscriptionContext {
                    store: self.store.clone(),
                    watchtower_store: self.store.clone(),
                    node_id: self.node_id.clone(),
                }));
            } else {
                let _ = reply.send(Err(format!("unknown tenant {tenant_id}")));
            }
        }
        Ok(())
    }
}

fn tick_rt(rt: &tokio::runtime::Runtime, advance: Duration) {
    rt.block_on(async {
        tokio::task::yield_now().await;
        if !advance.is_zero() {
            tokio::time::advance(advance).await;
        }
        tokio::task::yield_now().await;
    });
}

fn signed_node_announcement(key: &Privkey, ts: u64, label: &str) -> NodeAnnouncement {
    let mut name = [0u8; 32];
    let bytes = label.as_bytes();
    name[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
    NodeAnnouncement::new_signed(
        AnnouncedNodeName(name),
        FeatureVector::default(),
        vec!["/ip4/1.2.3.4/tcp/8228"
            .parse()
            .expect("valid public multiaddr")],
        key,
        get_chain_hash(),
        ts,
        0,
        UdtCfgInfos(Vec::new()),
        label.to_owned(),
    )
}

impl Driver {
    pub(super) fn gossip_partition_reroute(&mut self) -> Result<()> {
        use ckb_types::packed::OutPoint;
        use fnn::fiber::channel::{ChannelCommand, ChannelCommandWithId, UpdateCommand};
        use fnn::fiber::network::{BuildRouterCommand, HopRequire};
        use fnn::fiber::payment::SendPaymentCommand;
        use fnn::fiber::types::BroadcastMessageWithTimestamp;
        use fnn::fiber::FiberActorCommand;

        const AMOUNT: u128 = 10_000;
        const ALTERNATE_FEE_PPM: u128 = 10_000;
        const RAISED_FEE_PPM: u128 = 1_000_000;
        let [ab, bd, ac, cd] = [
            self.public_edge(0, 1, super::FUNDING_AMOUNT, 0)?,
            self.public_edge(1, 3, super::FUNDING_AMOUNT, 0)?,
            self.public_edge(0, 2, super::FUNDING_AMOUNT, 0)?,
            self.public_edge(2, 3, super::FUNDING_AMOUNT, ALTERNATE_FEE_PPM)?,
        ];
        let preferred = [ab, bd];
        let alternate = [ac, cd];
        let command = SendPaymentCommand {
            target_pubkey: Some(self.runtime.peers[3]),
            amount: Some(AMOUNT),
            keysend: Some(true),
            max_fee_amount: Some(AMOUNT * ALTERNATE_FEE_PPM / 1_000_000),
            max_fee_rate: Some(20),
            max_parts: Some(1),
            ..Default::default()
        };
        self.step()?;
        let baseline = self.pay(0, command.clone())?;
        let session = self.finish_route(baseline, &preferred)?;
        self.check_successful_route(&session, &[0, 1, 3], &preferred)?;
        for edge in &preferred {
            self.check_edge(edge, AMOUNT)?;
        }

        let outpoint = OutPoint::new(preferred[1].funding_tx.into(), 0);
        let payer_store = self.runtime.store(0)?;
        let (announcement_timestamp, announcement) = payer_store
            .get_latest_channel_announcement(&outpoint)
            .context("missing original B-D announcement")?;
        let [pk_a, pk_b] = [self.runtime.peers[0], self.runtime.peers[1]];
        let is_node1 = announcement.node1_id == pk_b;
        let route_through_b = BuildRouterCommand {
            amount: Some(AMOUNT),
            udt_type_script: None,
            hops_info: vec![
                HopRequire {
                    pubkey: pk_b,
                    channel_outpoint: Some(OutPoint::new(preferred[0].funding_tx.into(), 0)),
                },
                HopRequire {
                    pubkey: self.runtime.peers[3],
                    channel_outpoint: Some(outpoint.clone()),
                },
            ],
            final_tlc_expiry_delta: None,
        };
        let payer_graph_amount = |driver: &mut Self| -> Result<u128> {
            let reply = driver.runtime.request(0, |reply| {
                FiberActorCommand::BuildPaymentRouter(route_through_b.clone(), reply)
            })?;
            driver
                .reply("read B-D fee from the payer's live graph", reply)?
                .router_hops
                .first()
                .map(|hop| hop.amount_received)
                .context("empty route through B")
        };
        let original_update = payer_store
            .get_latest_channel_update(&outpoint, is_node1)
            .context("missing original B-D policy")?;
        ensure!(original_update.tlc_fee_proportional_millionths == 0);

        let mut disks = Vec::new();
        let mut open_gossip_store = |name| -> Result<_> {
            let path = self.runtime.storage_root.join(name);
            disks.push(SimulatedDisk::new_in_memory(&path).map_err(anyhow::Error::msg)?);
            open_store_with_migration(&path, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(anyhow::Error::msg)
        };
        let store_a = open_gossip_store("partition-gossip-a")?;
        let store_b = open_gossip_store("partition-gossip-b")?;
        for store in [&store_a, &store_b] {
            store.save_channel_announcement(announcement_timestamp, announcement.clone());
            store.save_channel_update(original_update.clone());
        }
        let routes_a = Arc::new(Mutex::new(BTreeMap::new()));
        let routes_b = Arc::new(Mutex::new(BTreeMap::new()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        let (_supervisor, _task, _svc_a, handle_a, _svc_b, handle_b) = rt.block_on(async {
            tokio::time::pause();
            let (supervisor, task) = Actor::spawn(None, NoopSupervisor, ()).await?;
            let (svc_a, handle_a) = GossipService::start_simulated(
                GossipConfig::simulation(
                    pk_a,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                ),
                store_a.clone(),
                self.runtime.chain_actor(0)?,
                self.runtime.chain_client(0)?,
                None,
                supervisor.get_cell(),
                Arc::new(SimGossipTransport {
                    local: pk_a,
                    routes: routes_a.clone(),
                }),
            )
            .await;
            let (svc_b, handle_b) = GossipService::start_simulated(
                GossipConfig::simulation(
                    pk_b,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                ),
                store_b.clone(),
                self.runtime.chain_actor(1)?,
                self.runtime.chain_client(1)?,
                None,
                supervisor.get_cell(),
                Arc::new(SimGossipTransport {
                    local: pk_b,
                    routes: routes_b.clone(),
                }),
            )
            .await;
            Ok::<_, anyhow::Error>((supervisor, task, svc_a, handle_a, svc_b, handle_b))
        })?;
        let connect = || -> Result<()> {
            routes_a.lock().unwrap().insert(1, (pk_b, handle_b.clone()));
            routes_b.lock().unwrap().insert(1, (pk_a, handle_a.clone()));
            handle_a.peer_connected(pk_b, TentacleSessionId::from(1), true)?;
            handle_b.peer_connected(pk_a, TentacleSessionId::from(1), false)?;
            Ok(())
        };
        connect()?;
        tick_rt(&rt, Duration::from_millis(50));
        routes_a.lock().unwrap().clear();
        routes_b.lock().unwrap().clear();
        handle_a.peer_disconnected(pk_b)?;
        handle_b.peer_disconnected(pk_a)?;
        for peer in [1, 2] {
            self.runtime.partition(0, peer, false);
        }
        self.runtime.captured_gossip = Some(Vec::new());
        let reply = self.runtime.request(1, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: preferred[1].channel,
                command: ChannelCommand::Update(
                    UpdateCommand {
                        enabled: None,
                        tlc_expiry_delta: None,
                        tlc_minimum_value: None,
                        tlc_fee_proportional_millionths: Some(RAISED_FEE_PPM),
                    },
                    reply,
                ),
            })
        })?;
        self.reply("B raises the forwarding fee for B-D", reply)?;
        let new_update =
            self.until("B emits a signed fee update", |s| {
                Ok(s.runtime.captured_gossip.as_ref().unwrap().iter().find_map(
                    |(origin, message)| match message {
                        BroadcastMessageWithTimestamp::ChannelUpdate(update)
                            if *origin == 1
                                && update.channel_outpoint == outpoint
                                && update.is_update_of_node_1() == is_node1
                                && update.tlc_fee_proportional_millionths == RAISED_FEE_PPM =>
                        {
                            Some(update.clone())
                        }
                        _ => None,
                    },
                ))
            })?;
        handle_b.try_broadcast(vec![BroadcastMessageWithTimestamp::ChannelUpdate(
            new_update.clone(),
        )])?;
        let fee = |store: &fnn::store::Store| {
            store
                .get_latest_channel_update(&outpoint, is_node1)
                .map(|update| update.tlc_fee_proportional_millionths)
        };
        for _ in 0..20 {
            tick_rt(&rt, Duration::from_millis(50));
        }
        ensure!(
            fee(&store_b) == Some(RAISED_FEE_PPM),
            "source gossip did not accept B's update"
        );
        ensure!(
            fee(&store_a) == Some(0) && fee(&payer_store) == Some(0),
            "gossip crossed the partition"
        );

        ensure!(
            payer_graph_amount(self)? == AMOUNT,
            "payer graph changed while partitioned"
        );
        for peer in [1, 2] {
            self.runtime.repair(0, peer, false);
        }
        connect()?;
        for _ in 0..80 {
            handle_a.tick_maintenance()?;
            handle_b.tick_maintenance()?;
            tick_rt(&rt, Duration::from_millis(50));
            if fee(&store_a) == Some(RAISED_FEE_PPM) {
                break;
            }
        }
        let received = store_a.get_latest_channel_update(&outpoint, is_node1);
        ensure!(
            received.as_ref() == Some(&new_update),
            "real gossip sync did not deliver B's fee update"
        );
        // The simulation NetworkActor uses this event where production subscribes to GossipService.
        self.runtime.inject_gossip(
            &[0],
            vec![BroadcastMessageWithTimestamp::ChannelUpdate(
                received.context("missing synced update")?,
            )],
        )?;
        self.wait_online(0, 2, &alternate[0].channel)?;
        self.step()?;
        ensure!(
            fee(&payer_store) == Some(RAISED_FEE_PPM),
            "payer did not apply synced policy"
        );
        ensure!(
            payer_graph_amount(self)? == AMOUNT + AMOUNT * RAISED_FEE_PPM / 1_000_000,
            "live graph did not incorporate the new forwarding fee"
        );
        let rerouted = self.pay(0, command)?;
        let session = self.finish_route(rerouted, &alternate)?;
        self.check_successful_route(&session, &[0, 2, 3], &alternate)?;
        ensure!(
            session.attempts().count() == 1,
            "payer tried the stale route before rerouting"
        );
        for edge in &preferred {
            self.check_edge(edge, AMOUNT)?;
        }
        self.check_edge(
            &alternate[0],
            AMOUNT + AMOUNT * ALTERNATE_FEE_PPM / 1_000_000,
        )?;
        self.check_edge(&alternate[1], AMOUNT)?;
        self.runtime.note(format_args!(
            "gossip partition kept the old B-D fee until healing; payment={rerouted} settled via C"
        ));
        Ok(())
    }

    /// Deterministic subsystem suite exercising ALL FIVE live production subsystems:
    /// - A: `StoreActor<Store>` scheduled/forced backup, real `restore::restore` + `mark_stale_channels`,
    ///   non-empty `mig_20261121_payment_hash_index` migration, `PubSubServerActor` burst, and zero-cache mode
    /// - B: Live `GossipService::start_simulated` (`GossipActor` + `GossipSyncingActor`) active/passive sync,
    ///   oversized-response peer ban, stale pruning, plus #1495/#1507/#1460 policy & cursor checks
    /// - C: Live `CchActor::with_simulated_lnd` + `CchOrderSchedulerActor` + `CchFiberAgent` end-to-end
    ///   ReceiveBTC UDT swap, crash/restart `ContinueStartupRecovery` expiry/cancel, plus state-machine guards
    /// - D: Live `CkbTxTracingActor::new_with_simulated_backend` confirmation/reorg/`-1111`/`WatchedInputSpent`,
    ///   `LiveCellsExclusionMap`, `held_cells`, and paginated `get_cells` cursor walks
    /// - E: Live `SubscriptionRpcServerImpl` + `BiscuitAuth` + `TenantTokenEpochs` + `RevocationWatch` +
    ///   `validate_token_for_ws_upgrade`
    pub(super) fn subsystem_suite(&mut self, _seed: u64) -> Result<()> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()?;
        rt.block_on(async {
            tokio::time::pause();
        });

        self.verify_subsystem_store_actor_restore_migration_pubsub(&rt)?;
        self.verify_subsystem_live_gossip_service(&rt)?;
        self.verify_subsystem_live_cch_actor(&rt)?;
        self.verify_subsystem_live_ckb_tx_tracing_actor(&rt)?;
        self.verify_subsystem_live_signing_subscriptions(&rt)?;

        self.runtime.note("subsystem_suite passed");
        Ok(())
    }

    fn verify_subsystem_store_actor_restore_migration_pubsub(
        &mut self,
        rt: &tokio::runtime::Runtime,
    ) -> Result<()> {
        let channel = self.open_channel()?;
        // 1. Verify zero-cache mode (`store_channel_cache_capacity = Some(0)`).
        let store_a = self.runtime.store(0)?;
        ensure!(
            simulation::cached_channel_matches_disk(&store_a, &channel).is_none(),
            "zero-cache node unexpectedly published an in-memory channel cache entry"
        );
        drop(store_a);
        self.probe(&channel)?;
        self.runtime.crash(0);
        for _ in 0..4 {
            self.step()?;
        }
        self.runtime.restart(0);
        self.wait_online(0, 1, &channel)?;
        self.probe(&channel)?;

        // 2. Put a real held TLC in flight on `0 -> 1` so node 0's live SQLite DB has both
        //    an active channel at risk of penalty (`mark_stale_channels`) and a non-empty
        //    pending payment hash set (`mig_20261121_payment_hash_index`).
        let held_preimage = Hash256::from([0x59; 32]);
        let held_hash: Hash256 = HashAlgorithm::CkbHash.hash(held_preimage).into();
        let held_key = Privkey::from([2u8; 32]);
        let held_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(25_000))
            .payment_hash(held_hash)
            .payment_secret(Hash256::from([0x5a; 32]))
            .payee_pub_key(held_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &held_key.0))?;
        self.runtime
            .store(1)?
            .insert_invoice(held_invoice.clone(), None)?;
        let sent_hash = self.pay(
            0,
            SendPaymentCommand {
                invoice: Some(held_invoice.to_string()),
                max_fee_rate: Some(20_000),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash == held_hash);
        self.until("subsystem A held TLC reaches Received on node 1", |s| {
            Ok((s.runtime.store(1)?.get_invoice_status(&held_hash)
                == Some(CkbInvoiceStatus::Received))
            .then_some(()))
        })?;

        // 3. Live `StoreActor<fnn::store::Store>`: ForceBackup, RequestBackup + PeriodicCheck
        //    (advancing Tokio virtual time >60s), sorted tenant key backup, and blocked-path error tolerance.
        let backup_root = self.runtime.storage_root.join("subsystem-backups");
        let key_dir = self.runtime.storage_root.join("subsystem-keys");
        let tenants_src = key_dir.join("tenants");
        std::fs::create_dir_all(tenants_src.join("tenant-z"))?;
        std::fs::create_dir_all(tenants_src.join("tenant-a"))?;
        let ckb_key = key_dir.join("key");
        let fiber_key = key_dir.join("sk");
        std::fs::write(&ckb_key, b"sim-ckb-key-bytes")?;
        std::fs::write(&fiber_key, b"sim-fiber-key-bytes")?;
        std::fs::write(tenants_src.join("tenant-z").join("sk"), b"tenant-z-sk")?;
        std::fs::write(tenants_src.join("tenant-a").join("sk"), b"tenant-a-sk")?;

        let live_store_0 = self.runtime.store(0)?;
        let _backup_disk = SimulatedDisk::new(&backup_root).map_err(|e| anyhow::anyhow!(e))?;
        let force_ts = self.clock_ms();
        let (store_actor, store_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                StoreActor::<Store>::new(),
                StoreActorInitializationParameter {
                    store: live_store_0.clone(),
                    backup_path: backup_root.clone(),
                    ckb_key_path: ckb_key.clone(),
                    fiber_key_path: fiber_key.clone(),
                    tenant_store_root: Some(tenants_src.clone()),
                    backup_interval_hours: 24,
                },
            )
            .await
        })?;
        rt.block_on(async {
            let force_res = ractor::call!(store_actor, StoreActorMessage::ForceBackup)?;
            force_res.map_err(|e| anyhow::anyhow!(e))
        })?;
        let backup_dir = backup_root.join(force_ts.to_string());
        ensure!(
            backup_dir.join("data.sqlite").is_file()
                && backup_dir.join("key").is_file()
                && backup_dir.join("sk").is_file()
                && backup_dir.join("tenants/tenant-a/sk").is_file()
                && backup_dir.join("tenants/tenant-z/sk").is_file(),
            "StoreActor ForceBackup missing expected DB/node/tenant files in {}",
            backup_dir.display()
        );

        // RequestBackup pulls deadline to now+60s; advancing >60s triggers PeriodicCheck backup.
        store_actor.send_message(StoreActorMessage::RequestBackup)?;
        tick_rt(rt, Duration::from_secs(1));
        self.advance_clock_by(62_000);
        let scheduled_ts = self.clock_ms();
        tick_rt(rt, Duration::from_secs(62));
        let scheduled_dir = backup_root.join(scheduled_ts.to_string());
        ensure!(
            scheduled_dir.join("data.sqlite").is_file(),
            "StoreActor RequestBackup + PeriodicCheck did not produce scheduled backup at {}",
            scheduled_dir.display()
        );
        store_actor.stop(None);
        let _ = rt.block_on(store_handle);

        // Blocked backup path error tolerance: ForceBackup returns Err, PeriodicCheck keeps actor alive.
        let blocked_path = self.runtime.storage_root.join("subsystem-blocked-backup");
        std::fs::write(&blocked_path, b"not-a-directory")?;
        let (bad_actor, bad_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                StoreActor::<Store>::new(),
                StoreActorInitializationParameter {
                    store: live_store_0.clone(),
                    backup_path: blocked_path.clone(),
                    ckb_key_path: ckb_key.clone(),
                    fiber_key_path: fiber_key.clone(),
                    tenant_store_root: None,
                    backup_interval_hours: 24,
                },
            )
            .await
        })?;
        let bad_res = rt.block_on(async {
            let _ = bad_actor.send_message(StoreActorMessage::PeriodicCheck);
            tokio::task::yield_now().await;
            ractor::call!(bad_actor, StoreActorMessage::ForceBackup)
        })?;
        ensure!(
            bad_res.is_err(),
            "StoreActor unexpectedly succeeded writing into a blocked file path"
        );
        bad_actor.stop(None);
        let _ = rt.block_on(bad_handle);

        // 4. Real `fnn::store::restore::restore`: `.bak.<virtual_ts>`, `ChannelState::Stale`, and tenant keys.
        let restore_target = self.runtime.storage_root.join("subsystem-restore-target");
        let restore_disk = SimulatedDisk::new(&restore_target).map_err(|e| anyhow::anyhow!(e))?;
        restore_disk.set_enforce_exclusive_writer(true);
        {
            let existing = open_store_with_migration(
                &restore_target,
                true,
                0,
                Box::new(|_| true),
                Box::new(|_| {}),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
            existing.put(b"sentinel", b"pre-restore");
            ensure!(
                restore_disk.assert_exclusive_restore_safe().is_err(),
                "exclusive restore safety guard must reject while live store handle is open"
            );
        }
        restore_disk
            .assert_exclusive_restore_safe()
            .map_err(|e| anyhow::anyhow!(e))?;
        self.coverage
            .hit("subsystem_exclusive_restore_lock_verified");
        let restored_keys = self.runtime.storage_root.join("subsystem-restored-keys");
        let restored_fiber_key = restored_keys.join("sk");
        let restored_ckb_key = restored_keys.join("key");
        let restored_tenants_root = restored_keys.join("tenants");
        self.advance_clock_by(1_000);
        let restore_ts = self.clock_ms();
        fnn::store::restore::restore(
            &backup_dir,
            &restore_target,
            &restored_fiber_key,
            &restored_ckb_key,
            Some(&restored_tenants_root),
        )
        .context("fnn::store::restore::restore failed")?;
        let safety_bak = restore_target.join(format!("data.sqlite.bak.{restore_ts}"));
        ensure!(
            safety_bak.is_file(),
            "restore did not create deterministic virtual-clock safety backup {}",
            safety_bak.display()
        );
        ensure!(
            std::fs::read(&restored_fiber_key)? == b"sim-fiber-key-bytes"
                && std::fs::read(&restored_ckb_key)? == b"sim-ckb-key-bytes"
                && std::fs::read(restored_tenants_root.join("tenant-a/sk"))? == b"tenant-a-sk"
                && std::fs::read(restored_tenants_root.join("tenant-z/sk"))? == b"tenant-z-sk",
            "restore did not restore node and sorted tenant keys faithfully"
        );
        let restored_store = open_store_with_migration(
            &restore_target,
            true,
            0,
            Box::new(|_| true),
            Box::new(|_| {}),
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        let restored_ch = restored_store
            .get_channel_actor_state(&channel)
            .context("restored store missing backed-up channel")?;
        ensure!(
            restored_ch.state == ChannelState::Stale,
            "restore::mark_stale_channels did not mark active channel Stale (got {:?})",
            restored_ch.state
        );
        drop(restored_store);

        // 5. Real non-empty `mig_20261121_payment_hash_index` migration from `20261113000001`.
        let mig_dir = self.runtime.storage_root.join("subsystem-mig-20261121");
        std::fs::create_dir_all(&mig_dir)?;
        std::fs::copy(backup_dir.join("data.sqlite"), mig_dir.join("data.sqlite"))?;
        let _mig_disk = SimulatedDisk::new(&mig_dir).map_err(|e| anyhow::anyhow!(e))?;
        {
            let raw = fiber_store::Store::open_db(&mig_dir).map_err(|e| anyhow::anyhow!(e))?;
            raw.put(MIGRATION_VERSION_KEY, b"20261113000001");
            for prefix in [
                PAYMENT_HASH_CHANNEL_ID_PREFIX,
                CHANNEL_PAYMENT_HASHES_PREFIX,
            ] {
                let keys: Vec<Vec<u8>> = raw
                    .prefix_iterator(vec![prefix])
                    .map(|(k, _)| k.to_vec())
                    .collect();
                for key in keys {
                    raw.delete(key);
                }
            }
        }
        let migrated =
            open_store_with_migration(&mig_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!("mig_20261121 migration failed: {e}"))?;
        simulation::verify_payment_hash_index(&migrated)
            .map_err(|e| anyhow::anyhow!("post-migration payment hash index mismatch: {e}"))?;
        ensure!(
            migrated.get(MIGRATION_VERSION_KEY).as_deref() == Some(LATEST_DB_VERSION.as_bytes()),
            "migration did not advance db-version to LATEST_DB_VERSION"
        );
        let expected_index_key = payment_hash_channel_id_key(&held_hash, &channel);
        ensure!(
            migrated.get(expected_index_key).is_some(),
            "mig_20261121 did not backfill held TLC payment hash index for {held_hash}"
        );
        drop(migrated);

        // 6. Real `PubSubServerActor` + `StoreChangePort` with a 64-event burst (>32 Ractor buffer, bug-a374fd53).
        rt.block_on(async {
            let (sup, sup_handle) = Actor::spawn(None, NoopSupervisor, ()).await?;
            let port = Arc::new(StoreChangePort::default());
            let mut module = RpcModule::new(());
            register_pub_sub_rpc(&mut module, &port, sup.get_cell()).await?;
            let (resp, mut rx) = module
                .raw_json_request(
                    r#"{"jsonrpc":"2.0","id":1,"method":"subscribe_store_changes","params":[]}"#,
                    128,
                )
                .await?;
            ensure!(
                !resp.get().contains("\"error\""),
                "subscribe_store_changes failed: {resp}"
            );
            tokio::task::yield_now().await;

            for i in 0..64u8 {
                let mut ph = [0u8; 32];
                ph[0] = i;
                ph[31] = 0xAA;
                let mut pre = [0u8; 32];
                pre[0] = i;
                pre[31] = 0x55;
                port.send(StoreChange::PutPreimage {
                    payment_hash: Hash256::from(ph),
                    payment_preimage: Hash256::from(pre),
                });
            }
            let tail_hash = Hash256::from([0xFE; 32]);
            port.send(StoreChange::PutCkbInvoiceStatus {
                payment_hash: tail_hash,
                invoice_status: CkbInvoiceStatus::Paid,
            });
            tokio::task::yield_now().await;

            let mut received = 0usize;
            for idx in 0..65usize {
                let raw = rx
                    .recv()
                    .await
                    .context("PubSubServerActor dropped StoreChange during 64-event burst")?;
                let parsed: serde_json::Value = serde_json::from_str(raw.get())?;
                let result = &parsed["params"]["result"];
                if idx < 64 {
                    let expected_prefix = format!("0x{:02x}", idx as u8);
                    let ph_str = result["PutPreimage"]["payment_hash"]
                        .as_str()
                        .unwrap_or_default();
                    ensure!(
                        ph_str.starts_with(&expected_prefix),
                        "PubSubServerActor event {idx} out of order: {result}"
                    );
                } else {
                    ensure!(
                        result["PutCkbInvoiceStatus"]["invoice_status"] == "Paid",
                        "PubSubServerActor trailing status event mismatch: {result}"
                    );
                }
                received += 1;
            }
            ensure!(received == 65);
            sup.stop(None);
            let _ = sup_handle.await;
            Ok::<_, anyhow::Error>(())
        })?;

        // Settle the held TLC cleanly so the channel is idle for subsequent subsystems.
        let mut settle_reply = self.runtime.request(1, |reply| {
            FiberActorCommand::SettleInvoice(held_hash, held_preimage, reply)
        })?;
        self.until("settle subsystem A held TLC", |_| {
            receive(&mut settle_reply)?.transpose().map_err(Into::into)
        })?;
        self.until("subsystem A held TLC reaches Paid", |s| {
            Ok(
                (s.runtime.payment_status(0, held_hash) == Some(PaymentStatus::Success)
                    && s.runtime.store(1)?.get_invoice_status(&held_hash)
                        == Some(CkbInvoiceStatus::Paid))
                .then_some(()),
            )
        })?;
        self.wait_payment_actor(0)?;

        self.runtime.note(
            "subsystem A live StoreActor/restore/mig_20261121/PubSubServerActor/zero-cache verified",
        );
        Ok(())
    }

    fn verify_subsystem_live_gossip_service(&mut self, rt: &tokio::runtime::Runtime) -> Result<()> {
        let store = self.runtime.store(0)?;
        let base_ts = self.clock_ms();

        // 1. #1495 Timestamp ordering: newer NodeAnnouncement must not be overwritten by stale one.
        let node_key = Privkey::from([0x61; 32]);
        let node_pk = node_key.pubkey();
        let newer = signed_node_announcement(&node_key, base_ts + 5_000, "newer-v2");
        let stale = signed_node_announcement(&node_key, base_ts + 1_000, "stale-v1");
        store.save_node_announcement(newer);
        store.save_node_announcement(stale);
        ensure!(
            store.get_latest_node_announcement_timestamp(&node_pk) == Some(base_ts + 5_000),
            "stale NodeAnnouncement overwrote newer timestamp (#1495 regression)"
        );

        // 2. #1507 Cursor pagination across 12 + 2 dynamically inserted announcements.
        let mut expected_pks = BTreeSet::new();
        for idx in 1..=12u8 {
            let k = Privkey::from([0x70 + idx; 32]);
            expected_pks.insert(k.pubkey());
            store.save_node_announcement(signed_node_announcement(
                &k,
                base_ts + 10_000 + u64::from(idx) * 100,
                &format!("peer-{idx}"),
            ));
        }
        let mut cursor = Cursor::default();
        let mut seen_cursors = BTreeSet::new();
        let mut seen_pks = BTreeSet::new();
        let mut pages = 0usize;
        let mut mid_inserted = false;
        loop {
            let page = store.get_broadcast_messages(&cursor, 4);
            if page.is_empty() {
                break;
            }
            pages += 1;
            ensure!(pages <= 20, "gossip cursor pagination looped endlessly");
            for msg in &page {
                let c = msg.cursor();
                ensure!(
                    seen_cursors.insert(c.to_bytes()),
                    "gossip cursor pagination emitted duplicate cursor"
                );
                if let BroadcastMessageWithTimestamp::NodeAnnouncement(ann) = msg {
                    seen_pks.insert(ann.node_id);
                }
            }
            cursor = page.last().unwrap().cursor();
            if !mid_inserted && pages == 2 {
                mid_inserted = true;
                for extra in 13..=14u8 {
                    let k = Privkey::from([0x70 + extra; 32]);
                    expected_pks.insert(k.pubkey());
                    store.save_node_announcement(signed_node_announcement(
                        &k,
                        base_ts + 20_000 + u64::from(extra) * 100,
                        &format!("peer-{extra}"),
                    ));
                }
            }
        }
        for pk in &expected_pks {
            ensure!(
                seen_pks.contains(pk),
                "gossip cursor pagination skipped node announcement {pk:?}"
            );
        }

        // 3. #1460 GossipPolicyState ban threshold + virtual-clock unban + ChannelUpdateLimiter.
        let policy_cfg = GossipPolicyConfig {
            ban: GossipBanConfig {
                threshold: 100,
                duration_ms: 60_000,
            },
            outbound_global: ByteRateLimitConfig {
                rate_bytes_per_sec: 1_000,
                burst_bytes: 2_000,
            },
            outbound_peer: ByteRateLimitConfig {
                rate_bytes_per_sec: 500,
                burst_bytes: 1_000,
            },
            outbound_delay_queue_capacity: 16,
            inbound_channel_update: ChannelUpdateRateLimitConfig {
                interval_ms: 10_000,
                burst: 2,
            },
        };
        let mut policy = GossipPolicyState::new(policy_cfg);
        let attacker_policy = Privkey::from([0x88; 32]).pubkey();
        let mut now_ms = self.clock_ms();
        for _ in 0..3 {
            ensure!(
                !policy.record_violation(
                    &attacker_policy,
                    GossipViolation::PolicyRejectedMessage,
                    now_ms
                ),
                "peer banned prematurely before reaching threshold 100"
            );
        }
        ensure!(
            policy.record_violation(
                &attacker_policy,
                GossipViolation::PolicyRejectedMessage,
                now_ms
            ),
            "peer was not banned on reaching threshold 100"
        );
        ensure!(policy.is_banned(&attacker_policy, now_ms + 30_000));
        ensure!(!policy.is_banned(&attacker_policy, now_ms + 61_000));
        ensure!(policy.allow_outbound_message(&attacker_policy, 1_000, now_ms));
        ensure!(!policy.allow_outbound_message(&attacker_policy, 500, now_ms));
        now_ms += 1_000;
        ensure!(policy.allow_outbound_message(&attacker_policy, 500, now_ms));

        let mut limiter = ChannelUpdateLimiter::new(ChannelUpdateRateLimitConfig {
            interval_ms: 10_000,
            burst: 2,
        });
        let key = ChannelUpdateLimiterKey::new(attacker_policy, OutPoint::default(), true);
        ensure!(limiter.try_acquire(&key, now_ms));
        ensure!(limiter.try_acquire(&key, now_ms));
        ensure!(!limiter.try_acquire(&key, now_ms));
        ensure!(limiter.try_acquire(&key, now_ms + 10_000));

        // 4. TWO LIVE `GossipService::start_simulated` instances (`GossipActor` + `GossipSyncingActor`):
        //    active sync, passive sync, oversized response ban -> DisconnectPeer(Banned), and stale pruning.
        let dir_a = self.runtime.storage_root.join("subsystem-gossip-a");
        let dir_b = self.runtime.storage_root.join("subsystem-gossip-b");
        let _disk_a = SimulatedDisk::new_in_memory(&dir_a).map_err(|e| anyhow::anyhow!(e))?;
        let _disk_b = SimulatedDisk::new_in_memory(&dir_b).map_err(|e| anyhow::anyhow!(e))?;
        let store_a =
            open_store_with_migration(&dir_a, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let store_b =
            open_store_with_migration(&dir_b, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let pk_a = Privkey::from([0xa1; 32]).pubkey();
        let pk_b = Privkey::from([0xa2; 32]).pubkey();
        let attacker_pk = Privkey::from([0xa9; 32]).pubkey();
        let chain_actor = self.runtime.chain_actor(0)?;
        let chain_client = self.runtime.chain_client(0)?;

        let routes_a = Arc::new(Mutex::new(BTreeMap::new()));
        let routes_b = Arc::new(Mutex::new(BTreeMap::new()));
        let transport_a: Arc<dyn SimulatedGossipTransport> = Arc::new(SimGossipTransport {
            local: pk_a,
            routes: routes_a.clone(),
        });
        let transport_b: Arc<dyn SimulatedGossipTransport> = Arc::new(SimGossipTransport {
            local: pk_b,
            routes: routes_b.clone(),
        });
        let disconnects = Arc::new(Mutex::new(Vec::new()));

        let (
            sup_a,
            sup_a_h,
            sup_b,
            sup_b_h,
            probe_actor,
            probe_h,
            _svc_a,
            handle_a,
            _svc_b,
            handle_b,
        ) = rt.block_on(async {
            let (sup_a, sup_a_h) = Actor::spawn(None, NoopSupervisor, ()).await?;
            let (sup_b, sup_b_h) = Actor::spawn(None, NoopSupervisor, ()).await?;
            let (probe_actor, probe_h) = Actor::spawn(
                None,
                DisconnectProbeActor {
                    disconnects: disconnects.clone(),
                },
                (),
            )
            .await?;
            let cfg_a = GossipConfig::simulation(
                pk_a,
                Duration::from_millis(200),
                GossipPolicyConfig::default(),
            );
            let cfg_b = GossipConfig::simulation(
                pk_b,
                Duration::from_millis(200),
                GossipPolicyConfig::default(),
            );
            let (svc_a, handle_a) = GossipService::start_simulated(
                cfg_a,
                store_a.clone(),
                chain_actor.clone(),
                chain_client.clone(),
                None,
                sup_a.get_cell(),
                transport_a,
            )
            .await;
            let (svc_b, handle_b) = GossipService::start_simulated(
                cfg_b,
                store_b.clone(),
                chain_actor,
                chain_client,
                Some(probe_actor.clone()),
                sup_b.get_cell(),
                transport_b,
            )
            .await;
            Ok::<_, anyhow::Error>((
                sup_a,
                sup_a_h,
                sup_b,
                sup_b_h,
                probe_actor,
                probe_h,
                svc_a,
                handle_a,
                svc_b,
                handle_b,
            ))
        })?;

        routes_a.lock().unwrap().insert(1, (pk_b, handle_b.clone()));
        routes_b.lock().unwrap().insert(1, (pk_a, handle_a.clone()));

        // Seed 6 signed NodeAnnouncements on A before connecting A <-> B.
        let gossip_ts = self.clock_ms();
        let mut active_pks = Vec::new();
        for idx in 1..=6u8 {
            let k = Privkey::from([0xb0 + idx; 32]);
            active_pks.push(k.pubkey());
            store_a.save_node_announcement(signed_node_announcement(
                &k,
                gossip_ts.saturating_sub(6_000) + u64::from(idx) * 500,
                &format!("active-{idx}"),
            ));
        }

        handle_a
            .peer_connected(pk_b, TentacleSessionId::from(1), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        handle_b
            .peer_connected(pk_a, TentacleSessionId::from(1), true)
            .map_err(|e| anyhow::anyhow!(e))?;
        handle_b
            .tick_maintenance()
            .map_err(|e| anyhow::anyhow!(e))?;
        handle_a
            .tick_maintenance()
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut synced_active = false;
        for _ in 0..80 {
            tick_rt(rt, Duration::from_millis(50));
            if active_pks
                .iter()
                .all(|pk| store_b.get_latest_node_announcement_timestamp(pk).is_some())
            {
                synced_active = true;
                break;
            }
        }
        ensure!(
            synced_active,
            "live GossipService active sync failed to replicate all 6 announcements from A to B"
        );

        // Passive sync: ensure B transitions to passive filter after active sync, then broadcast 2 new announcements on A.
        handle_b
            .tick_maintenance()
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            tick_rt(rt, Duration::from_millis(50));
        }
        self.advance_clock_by(1_000);
        let passive_ts = self.clock_ms();
        let mut passive_pks = Vec::new();
        let mut passive_msgs = Vec::new();
        for idx in 7..=8u8 {
            let k = Privkey::from([0xb0 + idx; 32]);
            passive_pks.push(k.pubkey());
            passive_msgs.push(BroadcastMessageWithTimestamp::NodeAnnouncement(
                signed_node_announcement(&k, passive_ts, &format!("passive-{idx}")),
            ));
        }
        handle_a
            .try_broadcast(passive_msgs)
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut synced_passive = false;
        for _ in 0..80 {
            handle_a
                .tick_maintenance()
                .map_err(|e| anyhow::anyhow!(e))?;
            handle_b
                .tick_maintenance()
                .map_err(|e| anyhow::anyhow!(e))?;
            tick_rt(rt, Duration::from_millis(50));
            if passive_pks
                .iter()
                .all(|pk| store_b.get_latest_node_announcement_timestamp(pk).is_some())
            {
                synced_passive = true;
                break;
            }
        }
        ensure!(
            synced_passive,
            "live GossipService passive sync failed to replicate live broadcasts from A to B"
        );

        // Malicious peer sending >MAX_NUM_OF_BROADCAST_MESSAGES (1001) in GetBroadcastMessagesResult must be banned.
        handle_b
            .peer_connected(attacker_pk, TentacleSessionId::from(2), false)
            .map_err(|e| anyhow::anyhow!(e))?;
        tick_rt(rt, Duration::from_millis(10));
        let dummy_msg: fnn::fiber_types::BroadcastMessage =
            BroadcastMessageWithTimestamp::NodeAnnouncement(signed_node_announcement(
                &Privkey::from([0xc1; 32]),
                passive_ts,
                "spam",
            ))
            .into();
        handle_b
            .receive_message(
                attacker_pk,
                GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                    id: 99,
                    messages: vec![dummy_msg; 1001],
                }),
            )
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            tick_rt(rt, Duration::from_millis(20));
        }
        {
            let recorded = disconnects.lock().unwrap();
            ensure!(
                recorded.iter().any(|(pk, reason)| *pk == attacker_pk
                    && matches!(reason, PeerDisconnectReason::Banned)),
                "live GossipActor did not ban attacker on oversized GetBroadcastMessagesResult: {recorded:?}"
            );
        }

        // Stale channel gossip pruning: stale ChannelAnnouncement is pruned while fresh one stays.
        let stale_outpoint = OutPoint::new(Hash256::from([0xd1; 32]).into(), 0);
        let fresh_outpoint = OutPoint::new(Hash256::from([0xd2; 32]).into(), 0);
        let ckb_xonly = secp256k1::PublicKey::from(Privkey::from([0xd3; 32]).pubkey())
            .x_only_public_key()
            .0;
        let stale_ca = fnn::fiber_types::ChannelAnnouncement {
            node1_signature: None,
            node2_signature: None,
            ckb_signature: None,
            features: 0,
            chain_hash: get_chain_hash(),
            channel_outpoint: stale_outpoint.clone(),
            node1_id: pk_a,
            node2_id: pk_b,
            ckb_key: ckb_xonly,
            capacity: 100_000,
            udt_type_script: None,
        };
        let fresh_ca = fnn::fiber_types::ChannelAnnouncement {
            channel_outpoint: fresh_outpoint.clone(),
            ..stale_ca.clone()
        };
        store_b.save_channel_announcement(passive_ts.saturating_sub(10_000), stale_ca);
        store_b.save_channel_announcement(passive_ts + 20_000, fresh_ca);
        let has_channel = |op: &OutPoint| {
            store_b
                .get_channel_timestamps_iter()
                .into_iter()
                .any(|(o, _)| o == *op)
        };
        ensure!(has_channel(&stale_outpoint));
        ensure!(has_channel(&fresh_outpoint));
        handle_b
            .prune_stale(passive_ts)
            .map_err(|e| anyhow::anyhow!(e))?;
        for _ in 0..10 {
            tick_rt(rt, Duration::from_millis(20));
        }
        ensure!(
            !has_channel(&stale_outpoint) && has_channel(&fresh_outpoint),
            "live GossipActor prune_stale did not prune stale channel while keeping fresh channel"
        );

        sup_a.stop(None);
        sup_b.stop(None);
        probe_actor.stop(None);
        rt.block_on(async {
            let _ = sup_a_h.await;
            let _ = sup_b_h.await;
            let _ = probe_h.await;
        });

        self.runtime.note(
            "subsystem B live GossipService active/passive sync, ban, prune, policy/cursors verified",
        );
        Ok(())
    }

    fn verify_subsystem_live_cch_actor(&mut self, rt: &tokio::runtime::Runtime) -> Result<()> {
        // 1. Open a real SimpleUDT channel `0 -> 1` so live `CchActor` routes a real UDT Fiber payment.
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let _udt_ch = self.open_udt_channel(0, 1, 100_000, 0, udt_script.clone())?;
        self.step()?;

        let cch_dir = self.runtime.storage_root.join("subsystem-cch-db");
        let _cch_disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let wrapped_btc_json: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc_json)?),
            order_expiry_delta_seconds: 36 * 3600,
            btc_final_tlc_expiry_delta_blocks: 360,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };

        let token1 = CancellationToken::new();
        let tracker1 = TaskTracker::new();
        let node0_actor = self.runtime.actor(0)?;
        let node0_port = self.runtime.store_change_port(0)?;

        let (cch_actor, cch_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config.clone(),
                    tracker: tracker1.clone(),
                    token: token1.clone(),
                    network_actor: Some(node0_actor.clone()),
                    node_keypair: Some(fnn::fiber::KeyPair::try_from([1u8; 32].as_slice()).unwrap()),
                    store: cch_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        node0_port.subscribe(cch_actor.clone());
        // Let startup recovery finish cleanly (no spawn_blocking).
        for _ in 0..5 {
            tick_rt(rt, Duration::from_millis(10));
        }

        // Flow 1: Full end-to-end live `ReceiveBTC` swap over the real UDT channel `0 -> 1`!
        let swap_preimage = Hash256::from([0xd1; 32]);
        let swap_hash: Hash256 = HashAlgorithm::Sha256.hash(swap_preimage).into();
        let payee_key = Privkey::from([2u8; 32]);
        let fiber_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(10_000))
            .udt_type_script(udt_script.clone())
            .payment_preimage(swap_preimage)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payment_secret(Hash256::from([0xd2; 32]))
            .expiry_time(Duration::from_secs(72 * 3600))
            .final_expiry_delta(6 * 3600 * 1000)
            .payee_pub_key(payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.runtime
            .store(1)?
            .insert_invoice(fiber_invoice.clone(), Some(swap_preimage))?;

        let (rx_tx, mut rx_recv) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::ReceiveBTC(
            ReceiveBTC {
                fiber_pay_req: fiber_invoice.to_string(),
            },
            rx_tx.into(),
        ))?;
        let created_order = self.until("live CchActor ReceiveBTC completes", |s| {
            tick_rt(rt, Duration::from_millis(20));
            match rx_recv.try_recv() {
                Ok(res) => Ok(Some(res.map_err(|e| anyhow::anyhow!("ReceiveBTC: {e}"))?)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    let _ = s;
                    Ok(None)
                }
                Err(e) => Err(anyhow::anyhow!("ReceiveBTC reply channel closed: {e}")),
            }
        })?;
        ensure!(
            created_order.status == CchOrderStatus::Pending
                && matches!(created_order.incoming_invoice, CchInvoice::Lightning(_)),
            "unexpected initial live CCH order: {created_order:?}"
        );

        // Simulate incoming Lightning hold invoice acceptance -> triggers real Fiber UDT payment -> LND settle!
        sim_lnd.accept_invoice(swap_hash);
        let settled_order = self.until("live CchActor ReceiveBTC reaches Success", |_| {
            tick_rt(rt, Duration::from_millis(20));
            let order = cch_store
                .get_cch_order(&swap_hash)
                .map_err(|e| anyhow::anyhow!(e))?;
            Ok((order.status == CchOrderStatus::Success).then_some(order))
        })?;
        ensure!(
            settled_order.payment_preimage == Some(swap_preimage)
                && sim_lnd.settled_preimage(&swap_hash) == Some(swap_preimage),
            "live CCH ReceiveBTC did not settle LND with exact SHA-256 preimage"
        );
        self.wait_payment_actor(0)?;

        // Flow 2: Crash while a second ReceiveBTC order is Pending -> restart CchActor ->
        //         `ContinueStartupRecovery` recovers it without spawn_blocking and expires/cancels it!
        let exp_preimage = Hash256::from([0xd5; 32]);
        let exp_hash: Hash256 = HashAlgorithm::Sha256.hash(exp_preimage).into();
        let exp_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(5_000))
            .udt_type_script(udt_script)
            .payment_preimage(exp_preimage)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payment_secret(Hash256::from([0xd6; 32]))
            .expiry_time(Duration::from_secs(72 * 3600))
            .final_expiry_delta(6 * 3600 * 1000)
            .payee_pub_key(payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.runtime
            .store(1)?
            .insert_invoice(exp_invoice.clone(), Some(exp_preimage))?;

        let (rx2_tx, mut rx2_recv) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::ReceiveBTC(
            ReceiveBTC {
                fiber_pay_req: exp_invoice.to_string(),
            },
            rx2_tx.into(),
        ))?;
        let pending_order = self.until("live CchActor second ReceiveBTC", |_| {
            tick_rt(rt, Duration::from_millis(20));
            match rx2_recv.try_recv() {
                Ok(res) => Ok(Some(
                    res.map_err(|e| anyhow::anyhow!("ReceiveBTC #2: {e}"))?,
                )),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("ReceiveBTC #2 channel closed: {e}")),
            }
        })?;
        ensure!(pending_order.status == CchOrderStatus::Pending);

        // Simulate abrupt crash of CchActor while order #2 is Pending.
        token1.cancel();
        cch_actor.stop(None);
        let _ = rt.block_on(cch_handle);
        drop(cch_store);

        // Advance virtual clock past the order's expiry window, reopen SQLite, and restart CchActor!
        self.advance_clock_by((cch_config.order_expiry_delta_seconds + 10) * 1_000);
        let reopened_cch =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let token2 = CancellationToken::new();
        let tracker2 = TaskTracker::new();
        let (cch_actor2, cch_handle2) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker2.clone(),
                    token: token2.clone(),
                    network_actor: Some(node0_actor),
                    node_keypair: None,
                    store: reopened_cch.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        let recovered_failed = self.until(
            "restarted CchActor ContinueStartupRecovery expires & cancels pending order",
            |_| {
                tick_rt(rt, Duration::from_millis(50));
                let order = reopened_cch
                    .get_cch_order(&exp_hash)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok(
                    (order.status == CchOrderStatus::Failed && sim_lnd.was_cancelled(&exp_hash))
                        .then_some(order),
                )
            },
        )?;
        ensure!(recovered_failed.status == CchOrderStatus::Failed);
        crate::oracle::audit_cch_orders(
            &reopened_cch,
            self.runtime.store(0).ok().as_ref(),
            "subsystem-live-cch",
        )?;
        token2.cancel();
        cch_actor2.stop(None);
        let _ = rt.block_on(cch_handle2);

        // 2. Preserve direct state-machine edge guards (#1546, #1573/#1602, #1498).
        let preimage = Hash256::from([0x91; 32]);
        let wrong_preimage = Hash256::from([0x92; 32]);
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let invoice_key = Privkey::from([0x93; 32]);
        let sm_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(100_000))
            .payment_hash(payment_hash)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payee_pub_key(invoice_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &invoice_key.0))?;
        let now_secs = self.clock_ms() / 1_000;
        let intent = CchReceiveBtcOrderCreation {
            created_at: now_secs,
            order_expiry_delta_seconds: 3_600,
            fiber_pay_req: sm_invoice.to_string(),
            payment_hash,
            amount_sats: 100_000,
            fee_sats: 500,
            wrapped_btc_type_script: ckb_types::packed::Script::default().into(),
            btc_final_tlc_expiry_delta_blocks: 40,
            max_outgoing_fee_percentage: 50,
        };
        reopened_cch.insert_receive_btc_order_creation(intent)?;
        let mut order = CchOrder {
            created_at: now_secs,
            expiry_delta_seconds: 3_600,
            wrapped_btc_type_script: ckb_types::packed::Script::default().into(),
            outgoing_pay_req: "lnbc-sim-dst".to_owned(),
            incoming_invoice: CchInvoice::Fiber(sm_invoice),
            payment_hash,
            payment_preimage: None,
            amount_sats: 100_000,
            fee_sats: 500,
            status: CchOrderStatus::Pending,
            failure_reason: None,
        };
        reopened_cch.complete_receive_btc_order_creation(order.clone())?;
        ensure!(reopened_cch
            .get_receive_btc_order_creation(&payment_hash)
            .is_err());

        // #1546: OutgoingPaymentChanged rejected while Pending.
        ensure!(matches!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Inflight,
                    payment_preimage: None,
                    failure_reason: None,
                },
            ),
            Err(CchError::InvalidTransition(..))
        ));
        ensure!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::IncomingInvoiceChanged {
                    status: CkbInvoiceStatus::Received,
                    failure_reason: None,
                },
            )? == Some(CchOrderStatus::IncomingAccepted)
        );
        ensure!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Inflight,
                    payment_preimage: None,
                    failure_reason: None,
                },
            )? == Some(CchOrderStatus::OutgoingInFlight)
        );
        // #1573/#1602: Late cancel and stale Created ignored while OutgoingInFlight.
        ensure!(CchOrderStateMachine::apply(
            &mut order,
            CchOrderEvent::IncomingInvoiceChanged {
                status: CkbInvoiceStatus::Cancelled,
                failure_reason: Some("late cancel".to_owned()),
            },
        )?
        .is_none());
        ensure!(CchOrderStateMachine::apply(
            &mut order,
            CchOrderEvent::OutgoingPaymentChanged {
                status: PaymentStatus::Created,
                payment_preimage: None,
                failure_reason: None,
            },
        )?
        .is_none());
        // #1498: Missing or mismatched preimage rejected.
        ensure!(matches!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Success,
                    payment_preimage: None,
                    failure_reason: None,
                },
            ),
            Err(CchError::SettledPaymentMissingPreimage)
        ));
        ensure!(matches!(
            CchOrderStateMachine::apply(
                &mut order,
                CchOrderEvent::OutgoingPaymentChanged {
                    status: PaymentStatus::Success,
                    payment_preimage: Some(wrong_preimage),
                    failure_reason: None,
                },
            ),
            Err(CchError::PreimageHashMismatch)
        ));

        self.runtime.note(
            "subsystem C live CchActor ReceiveBTC UDT swap, crash recovery, and state-machine guards verified",
        );
        Ok(())
    }

    fn verify_subsystem_live_ckb_tx_tracing_actor(
        &mut self,
        rt: &tokio::runtime::Runtime,
    ) -> Result<()> {
        let backend = Arc::new(self.runtime.chain.clone());
        let (tracing_actor, tracing_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                CkbTxTracingActor::with_client(backend),
                CkbTxTracingArguments {
                    rpc_url: "http://simulated.ckb.local".to_owned(),
                    polling_interval: Duration::from_millis(50),
                },
            )
            .await
        })?;

        let owner_key = Privkey::from([0xa5; 32]);
        let lock = SimulatedChain::wallet_lock_script(owner_key.clone());
        let make_output = |cap: u64| {
            CellOutput::new_builder()
                .capacity(cap)
                .lock(lock.clone())
                .build()
        };
        let secp_deps = fnn::ckb::contracts::get_cell_deps_sync(
            vec![fnn::ckb::contracts::Contract::Secp256k1Lock],
            &None,
        )?;
        let seed_genesis = TransactionBuilder::default()
            .outputs([
                make_output(700 * 100_000_000),
                make_output(500 * 100_000_000),
            ])
            .outputs_data([Bytes::default(), Bytes::default()])
            .build();
        let seed_hash = self.runtime.chain.mint_genesis_tx(seed_genesis);
        let unsigned_tx = TransactionBuilder::default()
            .cell_deps(secp_deps.clone())
            .input(ckb_types::packed::CellInput::new(
                OutPoint::new(seed_hash.into(), 0),
                0,
            ))
            .outputs([
                make_output(100 * 100_000_000),
                make_output(200 * 100_000_000),
                make_output(300 * 100_000_000),
            ])
            .outputs_data([Bytes::default(), Bytes::default(), Bytes::default()])
            .build();
        let tx = self
            .runtime
            .chain
            .sign_secp256k1_tx(unsigned_tx, &owner_key)?;
        let tx_hash: Hash256 = tx.hash().into();

        // 1. Live `CkbTxTracingActor`: Pending -> Proposed -> Committed (0 confs) -> REORG ->
        //    re-commit at higher block -> +2 block confirmations fires callback!
        self.runtime.chain.stage_pending_tx(tx);
        let (commit_tx, mut commit_rx) = tokio::sync::oneshot::channel();
        tracing_actor.send_message(CkbTxTracingMessage::CreateTracer(CkbTxTracer {
            tx_hash,
            confirmations: 2,
            mask: CkbTxTracingMask::Committed,
            watched_inputs: Vec::new(),
            callback: commit_tx.into(),
        }))?;
        for _ in 0..4 {
            tick_rt(rt, Duration::from_millis(60));
        }
        ensure!(
            commit_rx.try_recv().is_err(),
            "CkbTxTracingActor fired prematurely while tx was Pending"
        );

        ensure!(self.runtime.chain.propose_staged_tx(tx_hash));
        for _ in 0..4 {
            tick_rt(rt, Duration::from_millis(60));
        }
        ensure!(
            commit_rx.try_recv().is_err(),
            "CkbTxTracingActor fired prematurely while tx was Proposed"
        );

        self.runtime
            .chain
            .commit_staged_tx(tx_hash)
            .map_err(|e| anyhow::anyhow!("commit staged tx: {e}"))?;
        let Some(TxStatus::Committed(num1, hash1, _)) = self.runtime.chain.tx_status(tx_hash)
        else {
            anyhow::bail!("staged tx did not reach Committed");
        };
        for _ in 0..4 {
            tick_rt(rt, Duration::from_millis(60));
        }
        ensure!(
            commit_rx.try_recv().is_err(),
            "CkbTxTracingActor fired before reaching confirmations=2"
        );

        // Reorg before reaching 2 confirmations, then re-commit on a distinct higher block.
        self.advance_clock_by(10_000);
        ensure!(self.runtime.chain.reorg_committed_tx(tx_hash));
        for _ in 0..4 {
            tick_rt(rt, Duration::from_millis(60));
        }
        ensure!(
            commit_rx.try_recv().is_err(),
            "CkbTxTracingActor fired after tx was reorged back to Pending"
        );
        self.runtime
            .chain
            .commit_staged_tx(tx_hash)
            .map_err(|e| anyhow::anyhow!("re-commit reorged tx: {e}"))?;
        let Some(TxStatus::Committed(num2, hash2, _)) = self.runtime.chain.tx_status(tx_hash)
        else {
            anyhow::bail!("reorged tx did not re-commit");
        };
        ensure!(num2 > num1 && hash2 != hash1);

        // Advance tip by 30s (>= 2 blocks) so confirmations >= 2 is satisfied.
        self.advance_clock_by(30_000);
        let mut commit_result = None;
        for _ in 0..20 {
            tick_rt(rt, Duration::from_millis(60));
            if let Ok(res) = commit_rx.try_recv() {
                commit_result = Some(res);
                break;
            }
        }
        let commit_result = commit_result
            .context("CkbTxTracingActor did not fire after reorg + 2 confirmations")?;
        ensure!(
            matches!(commit_result.tx_status, TxStatus::Committed(n, ref h, _) if n == num2 && *h == hash2),
            "CkbTxTracingActor returned unexpected committed status: {commit_result:?}"
        );

        // 2. Live `ReportSendTxError` with `-1111` (`PoolRejectedRBF`) synthesizes `TxStatus::Rejected`.
        let unsigned_tx2 = TransactionBuilder::default()
            .cell_deps(secp_deps)
            .input(ckb_types::packed::CellInput::new(
                OutPoint::new(seed_hash.into(), 1),
                0,
            ))
            .output(make_output(400 * 100_000_000))
            .output_data(Bytes::default())
            .build();
        let tx2 = self
            .runtime
            .chain
            .sign_secp256k1_tx(unsigned_tx2, &owner_key)?;
        let tx2_hash: Hash256 = tx2.hash().into();
        let (rej_tx, mut rej_rx) = tokio::sync::oneshot::channel();
        tracing_actor.send_message(CkbTxTracingMessage::CreateTracer(CkbTxTracer {
            tx_hash: tx2_hash,
            confirmations: 0,
            mask: CkbTxTracingMask::Rejected,
            watched_inputs: Vec::new(),
            callback: rej_tx.into(),
        }))?;
        tick_rt(rt, Duration::from_millis(20));
        self.runtime.chain.arm_tx_pool_conflict(tx2_hash);
        let conflict_err = self
            .runtime
            .chain
            .submit_tx(tx2.clone())
            .expect_err("armed -1111 tx-pool conflict must fail");
        tracing_actor.send_message(CkbTxTracingMessage::ReportSendTxError(
            tx2_hash,
            conflict_err,
        ))?;
        let mut rej_res = None;
        for _ in 0..10 {
            tick_rt(rt, Duration::from_millis(60));
            if let Ok(res) = rej_rx.try_recv() {
                rej_res = Some(res);
                break;
            }
        }
        let rej_res = rej_res.context("CkbTxTracingActor did not synthesize Rejected on -1111")?;
        ensure!(
            matches!(rej_res.tx_status, TxStatus::Rejected(_)),
            "expected synthetic TxStatus::Rejected, got {:?}",
            rej_res.tx_status
        );
        // Clean retry after `-1111` succeeds.
        self.runtime
            .chain
            .submit_tx(tx2)
            .map_err(|e| anyhow::anyhow!("retry after -1111 failed: {e}"))?;

        // 2b. Live `get_transaction_status` pool-awareness check (PR #1908 Review #1):
        //     A tx marked `TxStatus::Rejected` in the CKB tx pool (without `ReportSendTxError`)
        //     is hidden from `get_transaction` (`only_committed = true`), so `CkbTxTracingActor`
        //     must discover it via `get_transaction_status`.
        let pool_rej_tx = TransactionBuilder::default().build();
        let pool_rej_hash: Hash256 = pool_rej_tx.hash().into();
        self.runtime
            .chain
            .stage_rejected_tx(pool_rej_tx, "PoolRejectedRBF");
        let (pool_rej_tx_ch, mut pool_rej_rx) = tokio::sync::oneshot::channel();
        tracing_actor.send_message(CkbTxTracingMessage::CreateTracer(CkbTxTracer {
            tx_hash: pool_rej_hash,
            confirmations: 0,
            mask: CkbTxTracingMask::Rejected,
            watched_inputs: Vec::new(),
            callback: pool_rej_tx_ch.into(),
        }))?;
        let mut pool_rej_res = None;
        for _ in 0..10 {
            tick_rt(rt, Duration::from_millis(60));
            if let Ok(res) = pool_rej_rx.try_recv() {
                pool_rej_res = Some(res);
                break;
            }
        }
        let pool_rej_res = pool_rej_res.context(
            "CkbTxTracingActor failed to observe pool Rejected via get_transaction_status",
        )?;
        ensure!(
            matches!(pool_rej_res.tx_status, TxStatus::Rejected(_)),
            "expected pool TxStatus::Rejected via get_transaction_status, got {:?}",
            pool_rej_res.tx_status
        );
        self.coverage
            .hit("subsystem_ckb_tx_tracing_pool_rejected_via_status");

        // 3. Live `WatchedInputSpent`: spend a watched live cell via a real secp256k1 conflict tx!
        let watched_outpoint = OutPoint::new(tx2_hash.into(), 0);
        let unseen_tx_hash = Hash256::from([0xee; 32]);
        let (spent_tx, mut spent_rx) = tokio::sync::oneshot::channel();
        tracing_actor.send_message(CkbTxTracingMessage::CreateTracer(CkbTxTracer {
            tx_hash: unseen_tx_hash,
            confirmations: 0,
            mask: CkbTxTracingMask::WatchedInputSpent,
            watched_inputs: vec![watched_outpoint.clone()],
            callback: spent_tx.into(),
        }))?;
        tick_rt(rt, Duration::from_millis(60));
        ensure!(
            spent_rx.try_recv().is_err(),
            "WatchedInputSpent fired before watched input was spent"
        );
        let payout_lock = SimulatedChain::wallet_lock_script(Privkey::from([0xa6; 32]));
        rt.block_on(self.runtime.chain.spend_outpoint_conflict(
            watched_outpoint.clone(),
            owner_key,
            payout_lock,
        ))?;
        let mut spent_res = None;
        for _ in 0..15 {
            tick_rt(rt, Duration::from_millis(60));
            if let Ok(res) = spent_rx.try_recv() {
                spent_res = Some(res);
                break;
            }
        }
        let spent_res = spent_res.context("CkbTxTracingActor did not detect WatchedInputSpent")?;
        ensure!(
            spent_res.watched_input_spent && matches!(spent_res.tx_status, TxStatus::Rejected(_)),
            "unexpected WatchedInputSpent result: {spent_res:?}"
        );

        // 4. `LiveCellsExclusionMap` lifecycle (`add_transaction_view`, `commit`, `truncate`, `remove`) + `held_cells`.
        let mut exclusion = LiveCellsExclusionMap::new();
        let ex_tx = TransactionBuilder::default()
            .input(ckb_types::packed::CellInput::new(
                OutPoint::new(tx_hash.into(), 0),
                0,
            ))
            .build();
        let ex_hash = ex_tx.hash();
        exclusion.add_transaction_view(&ex_tx);
        exclusion.commit(&ex_hash, 100);
        exclusion.truncate(105);
        exclusion.truncate(1_000);
        exclusion.remove(&ex_hash);
        ensure!(
            simulation::held_funding_cell_outpoints()
                .into_iter()
                .all(|op| self.runtime.chain.live_cell(&op).is_none()),
            "unexpected leaked live held funding cells"
        );

        // 5. Paginated cell-search cursor stress (limit=1 across remaining 3 live cells under `lock`).
        let search_key = SearchKey {
            script: lock.into(),
            script_type: ScriptType::Lock,
            script_search_mode: Some(SearchMode::Exact),
            filter: None,
            with_data: Some(true),
            group_by_transaction: None,
        };
        let full = self
            .runtime
            .chain
            .query_cells_paginated(&search_key, 100, None);
        ensure!(
            full.objects.len() == 3,
            "expected 3 live cells under test lock after spending tx2[0], got {}",
            full.objects.len()
        );
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        for _ in 0..10 {
            let page = self
                .runtime
                .chain
                .query_cells_paginated(&search_key, 1, cursor);
            if page.objects.is_empty() {
                break;
            }
            for cell in &page.objects {
                let op: OutPoint = cell.out_point.clone().into();
                ensure!(
                    seen.insert(op.as_bytes().to_vec()),
                    "paginated get_cells returned duplicate outpoint"
                );
            }
            if page.last_cursor.is_empty() {
                break;
            }
            cursor = Some(page.last_cursor);
        }
        ensure!(
            seen.len() == 3,
            "paginated get_cells(limit=1) returned {} unique cells, expected 3",
            seen.len()
        );

        tracing_actor.stop(None);
        let _ = rt.block_on(tracing_handle);
        self.runtime.note(
            "subsystem D live CkbTxTracingActor reorg/-1111/WatchedInputSpent/exclusion/pagination verified",
        );
        Ok(())
    }

    fn verify_subsystem_live_signing_subscriptions(
        &mut self,
        rt: &tokio::runtime::Runtime,
    ) -> Result<()> {
        let store_0 = self.runtime.store(0)?;
        let signing_events = self.runtime.signing_events(0)?;

        let priv_key = PrivateKey::from_bytes(&[0x3c; 32], Algorithm::Ed25519)
            .map_err(|e| anyhow::anyhow!("biscuit privkey: {e}"))?;
        let root_kp = KeyPair::from(&priv_key);
        let pub_str = root_kp.public().to_string();
        let epochs = TenantTokenEpochs::default();
        let auth = Arc::new(
            BiscuitAuth::from_pubkey(pub_str)?
                .with_lsp_enabled(true)
                .with_tenant_token_epochs(epochs.clone()),
        );

        let now_secs = self.clock_ms() / 1_000;
        let future_time = std::time::UNIX_EPOCH + Duration::from_secs(now_secs + 3_600);
        let past_time = std::time::UNIX_EPOCH + Duration::from_secs(now_secs.saturating_sub(60));
        let tenant_name = "tenant-sub";
        let tenant_id = TenantId::new(tenant_name.to_owned()).map_err(|e| anyhow::anyhow!(e))?;

        let valid_builder = biscuit!(
            r#"
                tenant({tenant_name});
                token_epoch(0);
                write("subscriptions");
                read("channels");
                read("watchtower");
                check if time($t), $t <= {future_time};
            "#
        );
        let valid_token = simulation::build_biscuit(valid_builder, &root_kp)
            .map_err(|e| anyhow::anyhow!("valid biscuit: {e}"))?
            .to_base64()
            .map_err(|e| anyhow::anyhow!(e))?;

        let expired_builder = biscuit!(
            r#"
                tenant({tenant_name});
                token_epoch(0);
                write("subscriptions");
                read("channels");
                check if time($t), $t <= {past_time};
            "#
        );
        let expired_token = simulation::build_biscuit(expired_builder, &root_kp)
            .map_err(|e| anyhow::anyhow!("expired biscuit: {e}"))?
            .to_base64()
            .map_err(|e| anyhow::anyhow!(e))?;

        // 1. `validate_token_for_ws_upgrade` honors virtual clock expiry (authorizer_builder).
        auth.validate_token_for_ws_upgrade(&valid_token)
            .context("valid epoch-0 tenant token must pass WS upgrade validation")?;
        ensure!(
            auth.validate_token_for_ws_upgrade(&expired_token).is_err(),
            "expired tenant token must fail WS upgrade validation under virtual clock"
        );

        // 2. Live `SubscriptionRpcServerImpl` tenant stream + `RevocationWatch` immediate termination!
        let (stub_lsp, stub_lsp_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                StubTenantLspActor {
                    expected_tenant: tenant_id.clone(),
                    store: store_0.clone(),
                    node_id: NodeId::local(),
                },
                (),
            )
            .await
        })?;
        let mut sub_module = RpcModule::new(());
        sub_module.merge(SubscriptionRpcServerImpl::into_simulation_rpc_module(
            signing_events,
            store_0,
            Some(stub_lsp.clone()),
            true,
            true,
        ))?;
        sub_module.extensions_mut().insert(RpcAuthorization {
            auth: auth.clone(),
            token: Some(valid_token.clone()),
        });

        let (resp, mut rx) = rt.block_on(async {
            sub_module
                .raw_json_request(
                    r#"{"jsonrpc":"2.0","id":1,"method":"subscribe","params":["channel_signing"]}"#,
                    16,
                )
                .await
        })?;
        ensure!(
            !resp.get().contains("\"error\""),
            "SubscriptionRpcServerImpl subscribe failed: {resp}"
        );
        tick_rt(rt, Duration::from_millis(20));

        // Revoking tenant token epoch immediately tears down active subscription via RevocationWatch
        // AND rejects subsequent WS upgrades!
        epochs.set(tenant_id, 1);
        ensure!(
            auth.validate_token_for_ws_upgrade(&valid_token).is_err(),
            "revoked epoch-0 token must fail WS upgrade validation after epoch bump"
        );
        let closed = rt.block_on(async {
            for _ in 0..20 {
                tokio::task::yield_now().await;
                match rx.try_recv() {
                    Ok(_) => continue,
                    Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => return true,
                    Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                        tokio::time::advance(Duration::from_millis(20)).await;
                    }
                }
            }
            false
        });
        ensure!(
            closed,
            "RevocationWatch did not terminate active SubscriptionRpcServerImpl stream on epoch bump"
        );

        stub_lsp.stop(None);
        let _ = rt.block_on(stub_lsp_handle);
        self.runtime.note(
            "subsystem E live SubscriptionRpcServerImpl, BiscuitAuth WS upgrade, and RevocationWatch verified",
        );
        Ok(())
    }

    /// CCH-01 regression: A `SendBTC` order whose remaining incoming TLC expiry yields
    /// `1 <= max_outgoing_seconds <= 599` must NOT dispatch an outgoing LND `SendPaymentV2`
    /// with `cltv_limit = 0` (which disables LND's CLTV cap). It must fail the order safely.
    pub(super) fn cch_zero_cltv_limit(&mut self) -> Result<()> {
        let node0_actor = self.until("CCH-01: node 0 booted", |s| Ok(s.runtime.actor(0).ok()))?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let root = tempfile::tempdir()?;
        let cch_dir = root.path().join("cch_zero_cltv");
        let _cch_disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let wrapped_btc_json: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        // Configure order_expiry_delta_seconds near ckb_final_tlc_expiry_delta_seconds so an
        // incoming Fiber hold invoice accepted near order expiry leaves remaining in 2..=1198s
        // -> max_outgoing_seconds = remaining / 2 in 1..=599s!
        let order_expiry = 36 * 3600u64;
        let ckb_final_tlc = order_expiry + 600;
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc_json)?),
            order_expiry_delta_seconds: order_expiry,
            ckb_final_tlc_expiry_delta_seconds: ckb_final_tlc,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };

        let token = CancellationToken::new();
        let tracker = TaskTracker::new();
        let node0_keypair = fnn::fiber::KeyPair::try_from([1u8; 32].as_slice())
            .map_err(|e| anyhow::anyhow!("node0 keypair: {e}"))?;

        let (cch_actor, cch_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker.clone(),
                    token: token.clone(),
                    network_actor: Some(node0_actor),
                    node_keypair: Some(node0_keypair),
                    store: cch_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        // Build an outgoing BTC BOLT11 invoice with min_final_cltv_expiry_delta = 0.
        let preimage = Hash256::from([0xC1; 32]);
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let btc_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            payment_hash,
            10_000_000,
            0, // min_final_cltv_expiry_delta = 0
            72 * 3600,
            now_secs,
        );

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req,
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let order = self.until("CCH-01: SendBTC order created", |_| {
            tick_rt(&rt, Duration::from_millis(20));
            match rx.try_recv() {
                Ok(res) => Ok(Some(res.map_err(|e| anyhow::anyhow!("SendBTC: {e}"))?)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("SendBTC reply channel closed: {e}")),
            }
        })?;
        ensure!(
            order.status == CchOrderStatus::Pending,
            "expected Pending SendBTC order, got {:?}",
            order.status
        );

        // Advance virtual clock so remaining = ckb_final_tlc - elapsed = 610s
        // -> max_outgoing_seconds = 610 / 2 = 305s (in 1..=599s, so 305 / 600 == 0 blocks!).
        self.advance_clock_by((order_expiry - 10) * 1_000);

        // Deliver incoming Fiber hold invoice acceptance -> triggers SendOutgoingPaymentDispatcher.
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Received,
                failure_reason: None,
            },
        ))?;

        let final_order = self.until(
            "CCH-01: order transitions to Failed and cancels incoming Fiber hold invoice",
            |s| {
                tick_rt(&rt, Duration::from_millis(20));
                let sent = sim_lnd.sent_payments();
                if let Some((h, cltv_limit, _)) = sent.first() {
                    anyhow::bail!(
                        "CCH-01: LND send_payment_v2 was dispatched with cltv_limit={cltv_limit} for payment {h} (zero CLTV disables LND cap!)"
                    );
                }
                let ord = cch_store
                    .get_cch_order(&payment_hash)
                    .map_err(|e| anyhow::anyhow!(e))?;
                let inv_cancelled = s
                    .runtime
                    .store(0)
                    .ok()
                    .and_then(|st| st.get_invoice_status(&payment_hash))
                    == Some(CkbInvoiceStatus::Cancelled);
                Ok((ord.status == CchOrderStatus::Failed && inv_cancelled).then_some(ord))
            },
        )?;
        ensure!(
            sim_lnd.sent_payments().is_empty(),
            "CCH-01: expected zero LND send_payment_v2 calls, got {:?}",
            sim_lnd.sent_payments()
        );
        ensure!(
            final_order.status == CchOrderStatus::Failed,
            "CCH-01: expected Failed order status, got {:?}",
            final_order.status
        );
        crate::oracle::audit_cch_orders(
            &cch_store,
            self.runtime.store(0).ok().as_ref(),
            "cch-zero-cltv",
        )?;

        token.cancel();
        cch_actor.stop(None);
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        drop(cch_handle);
        self.runtime.note(format_args!(
            "CCH-01 verified: SendBTC with 305s remaining rejected safely without LND cltv_limit=0 payment={payment_hash}"
        ));
        Ok(())
    }

    /// CCH-02 regression: A Fiber `StoreChange::PutPaymentSession(Failed)` carrying the same
    /// `payment_hash` on a shared Fiber node must NOT transition an active `SendBTC` order
    /// (whose outgoing backend is Lightning) to `Failed` or cancel its incoming Fiber hold invoice.
    pub(super) fn cch_payment_source_isolation(&mut self) -> Result<()> {
        let node0_actor = self.until("CCH-02: node 0 booted", |s| Ok(s.runtime.actor(0).ok()))?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let root = tempfile::tempdir()?;
        let cch_dir = root.path().join("cch_payment_source_isolation");
        let _cch_disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let wrapped_btc_json: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc_json)?),
            order_expiry_delta_seconds: 36 * 3600,
            ckb_final_tlc_expiry_delta_seconds: 60 * 3600,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };

        let token = CancellationToken::new();
        let tracker = TaskTracker::new();
        let node0_keypair = fnn::fiber::KeyPair::try_from([1u8; 32].as_slice())
            .map_err(|e| anyhow::anyhow!("node0 keypair: {e}"))?;

        let (cch_actor, cch_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker.clone(),
                    token: token.clone(),
                    network_actor: Some(node0_actor),
                    node_keypair: Some(node0_keypair),
                    store: cch_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        let preimage = Hash256::from([0xC2; 32]);
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let btc_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            payment_hash,
            10_000_000,
            24,
            72 * 3600,
            now_secs,
        );

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req,
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let order = self.until("CCH-02: SendBTC order created", |_| {
            tick_rt(&rt, Duration::from_millis(20));
            match rx.try_recv() {
                Ok(res) => Ok(Some(res.map_err(|e| anyhow::anyhow!("SendBTC: {e}"))?)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("SendBTC reply channel closed: {e}")),
            }
        })?;
        ensure!(order.status == CchOrderStatus::Pending);

        // Incoming Fiber hold invoice is received -> SendBTC dispatches outgoing LND payment.
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Received,
                failure_reason: None,
            },
        ))?;
        self.until("CCH-02: LND send_payment_v2 dispatched", |_| {
            tick_rt(&rt, Duration::from_millis(20));
            Ok((!sim_lnd.sent_payments().is_empty()).then_some(()))
        })?;

        // Now an unrelated Fiber payment attempt on the shared Fiber node fails with the
        // SAME payment_hash and emits StoreChange::PutPaymentSession(Failed).
        let failed_fiber_session = fnn::fiber_types::PaymentSession {
            request: fnn::fiber_types::SendPaymentData {
                target_pubkey: Privkey::from([9u8; 32]).pubkey(),
                amount: 10_000,
                payment_hash,
                invoice: None,
                final_tlc_expiry_delta: 6 * 3600 * 1000,
                tlc_expiry_limit: 24 * 3600 * 1000,
                timeout: None,
                max_fee_amount: None,
                max_parts: None,
                keysend: false,
                udt_type_script: None,
                preimage: None,
                custom_records: None,
                allow_self_payment: false,
                hop_hints: vec![],
                router: vec![],
                allow_mpp: false,
                dry_run: false,
                trampoline_hops: None,
                trampoline_context: None,
                upstream_tlc_key: None,
            },
            last_error: Some("shared-node decoy Fiber payment failed".to_string()),
            last_error_code: None,
            try_limit: 1,
            status: PaymentStatus::Failed,
            created_at: now_secs * 1000,
            last_updated_at: now_secs * 1000,
            cached_attempts: vec![],
        };
        cch_actor.send_message(CchMessage::StoreChangeEvent(
            StoreChange::PutPaymentSession {
                payment_hash,
                payment_session: failed_fiber_session,
                payment_preimage: None,
            },
        ))?;
        for _ in 0..10 {
            tick_rt(&rt, Duration::from_millis(20));
            self.step()?;
        }

        let after_order = cch_store
            .get_cch_order(&payment_hash)
            .map_err(|e| anyhow::anyhow!(e))?;
        ensure!(
            after_order.status != CchOrderStatus::Failed,
            "CCH-02: Fiber PaymentChanged(Failed) wrongly transitioned SendBTC order to Failed!"
        );
        let fiber_invoice_status = self.runtime.store(0)?.get_invoice_status(&payment_hash);
        ensure!(
            fiber_invoice_status != Some(CkbInvoiceStatus::Cancelled),
            "CCH-02: Fiber PaymentChanged(Failed) wrongly cancelled active SendBTC hold invoice!"
        );
        crate::oracle::audit_cch_orders(
            &cch_store,
            self.runtime.store(0).ok().as_ref(),
            "cch-payment-source-isolation",
        )?;

        token.cancel();
        cch_actor.stop(None);
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        drop(cch_handle);
        self.runtime.note(format_args!(
            "CCH-02 verified: Fiber PaymentChanged(Failed) ignored for SendBTC order payment={payment_hash} status={:?}",
            after_order.status
        ));
        Ok(())
    }

    /// CCH-03 regression:
    /// 1. 100 unpaid `Pending` orders must NOT starve subsequent valid orders for 36 hours (stale
    ///    unpaid reservations are evicted after the short unpaid reservation TTL).
    /// 2. `CchMessage::ReceiveBTC` must NOT block `CchActor::handle` inline while awaiting
    ///    external network I/O (concurrent `GetCchOrder` must respond immediately).
    pub(super) fn cch_tracker_starvation_and_receive_nonblocking(&mut self) -> Result<()> {
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let _udt_ch = self.open_udt_channel(0, 1, 100_000, 0, udt_script.clone())?;
        self.step()?;

        let node0_actor = self.runtime.actor(0)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let root = tempfile::tempdir()?;
        let cch_dir = root.path().join("cch_tracker_starvation");
        let _cch_disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let wrapped_btc_json: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc_json)?),
            order_expiry_delta_seconds: 36 * 3600,
            ckb_final_tlc_expiry_delta_seconds: 60 * 3600,
            btc_final_tlc_expiry_delta_blocks: 360,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };

        let token = CancellationToken::new();
        let tracker = TaskTracker::new();
        let node0_keypair = fnn::fiber::KeyPair::try_from([1u8; 32].as_slice())
            .map_err(|e| anyhow::anyhow!("node0 keypair: {e}"))?;

        let (cch_actor, cch_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker.clone(),
                    token: token.clone(),
                    network_actor: Some(node0_actor),
                    node_keypair: Some(node0_keypair),
                    store: cch_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        // Part 1: Flood 100 unpaid SendBTC orders at t=0.
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let mut first_hash = Hash256::default();
        for idx in 0u16..100 {
            let mut preimage_bytes = [0xD3; 32];
            preimage_bytes[0] = (idx & 0xff) as u8;
            preimage_bytes[1] = (idx >> 8) as u8;
            let preimage = Hash256::from(preimage_bytes);
            let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
            if idx == 0 {
                first_hash = payment_hash;
            }
            let btc_pay_req = build_simulated_bolt11_invoice(
                Currency::Fibd,
                payment_hash,
                10_000_000,
                24,
                72 * 3600,
                now_secs,
            );
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor.send_message(CchMessage::SendBTC(
                SendBTC {
                    btc_pay_req,
                    currency: Currency::Fibd,
                },
                tx.into(),
            ))?;
            let order = self.until("CCH-03: unpaid SendBTC flood order created", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(
                        res.map_err(|e| anyhow::anyhow!("SendBTC #{idx}: {e}"))?,
                    )),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("SendBTC #{idx} reply channel closed: {e}")),
                }
            })?;
            ensure!(order.status == CchOrderStatus::Pending);
        }

        // Advance virtual clock by 20 minutes: SendBTC orders with open Fiber invoices MUST NOT
        // be blindly TTL-evicted or exceed MAX_TRACKED_PAYMENTS (100). A 101st SendBTC must fail
        // with LndPaymentTrackerCapacityExceeded until an existing order's Fiber invoice finishes.
        self.advance_clock_by(20 * 60 * 1_000);
        let valid_preimage = Hash256::from([0xE1; 32]);
        let valid_hash: Hash256 = HashAlgorithm::Sha256.hash(valid_preimage).into();
        let valid_now = fnn::now_timestamp_as_millis_u64() / 1_000;
        let valid_btc_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            valid_hash,
            10_000_000,
            24,
            72 * 3600,
            valid_now,
        );
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: valid_btc_pay_req.clone(),
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let overflow_res = self.until("CCH-03: 101st SendBTC rejected at capacity", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            match rx.try_recv() {
                Ok(res) => Ok(Some(res)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("SendBTC #101 reply channel closed: {e}")),
            }
        })?;
        ensure!(
            matches!(
                overflow_res,
                Err(CchError::LndPaymentTrackerCapacityExceeded(_))
            ),
            "CCH-03 (#13): SendBTC with 100 open Fiber invoices must not blindly TTL-evict or exceed MAX_TRACKED_PAYMENTS; got {overflow_res:?}"
        );
        self.coverage.hit("cch_send_btc_open_invoice_protected");

        // Cancel the first order's Fiber invoice -> its payment tracker slot is reclaimed via
        // lifecycle coupling, and the 101st SendBTC order now succeeds cleanly.
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash: first_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Cancelled,
                failure_reason: None,
            },
        ))?;
        self.until(
            "CCH-03: first SendBTC order marked Failed after cancel",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = cch_store
                    .get_cch_order(&first_hash)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok((order.status == CchOrderStatus::Failed).then_some(()))
            },
        )?;

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: valid_btc_pay_req,
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let valid_order = self.until(
            "CCH-03: 101st valid SendBTC admitted after lifecycle release",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(res.map_err(|e| {
                        anyhow::anyhow!(
                            "CCH-03: 101st valid SendBTC failed after slot release: {e}"
                        )
                    })?)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!(
                        "SendBTC #101 retry reply channel closed: {e}"
                    )),
                }
            },
        )?;
        ensure!(valid_order.status == CchOrderStatus::Pending);

        // Part 2: Stall ReceiveBTC's LND add_hold_invoice behind a Notify gate and verify
        // CchActor::handle does NOT block inline (GetCchOrder must reply immediately!).
        let gate = Arc::new(tokio::sync::Notify::new());
        let entered = Arc::new(tokio::sync::Notify::new());
        sim_lnd.set_add_hold_invoice_gate(Some(gate.clone()), Some(entered.clone()));

        let recv_preimage = Hash256::from([0xE2; 32]);
        let payee_key = Privkey::from([2u8; 32]);
        let fiber_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(10_000))
            .udt_type_script(udt_script)
            .payment_preimage(recv_preimage)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payment_secret(Hash256::from([0xE3; 32]))
            .expiry_time(Duration::from_secs(72 * 3600))
            .final_expiry_delta(6 * 3600 * 1000)
            .payee_pub_key(payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.runtime
            .store(1)?
            .insert_invoice(fiber_invoice.clone(), Some(recv_preimage))?;

        let (recv_tx, mut recv_rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::ReceiveBTC(
            ReceiveBTC {
                fiber_pay_req: fiber_invoice.to_string(),
            },
            recv_tx.into(),
        ))?;

        // Drive simulation until ReceiveBTC reaches the paused add_hold_invoice call.
        for _ in 0..10 {
            tick_rt(&rt, Duration::from_millis(20));
            self.step()?;
        }
        ensure!(
            recv_rx.try_recv().is_err(),
            "ReceiveBTC should still be paused on add_hold_invoice gate"
        );

        // Send GetCchOrder while ReceiveBTC is paused on I/O: CchActor mailbox must answer!
        let (get_tx, mut get_rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::GetCchOrder(first_hash, get_tx.into()))?;
        let mut got_order = None;
        for _ in 0..15 {
            tick_rt(&rt, Duration::from_millis(10));
            if let Ok(res) = get_rx.try_recv() {
                got_order = Some(res.map_err(|e| anyhow::anyhow!("GetCchOrder: {e}"))?);
                break;
            }
        }
        ensure!(
            got_order.is_some(),
            "CCH-03: CchActor::handle blocked inline on ReceiveBTC I/O; GetCchOrder stalled!"
        );

        // Concurrent cross-direction race (#4): while ReceiveBTC is paused on LND add_hold_invoice,
        // a concurrent SendBTC for the SAME payment_hash MUST be rejected with ConflictingSendBTCRequest!
        let conflict_hash = *fiber_invoice.payment_hash();
        let conflict_btc_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            conflict_hash,
            10_000_000,
            24,
            72 * 3600,
            fnn::now_timestamp_as_millis_u64() / 1_000,
        );
        let (conf_tx, mut conf_rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: conflict_btc_req,
                currency: Currency::Fibd,
            },
            conf_tx.into(),
        ))?;
        let conflict_res = self.until(
            "CCH #4: concurrent SendBTC rejected while ReceiveBTC pending",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match conf_rx.try_recv() {
                    Ok(res) => Ok(Some(res)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("SendBTC conflict reply closed: {e}")),
                }
            },
        )?;
        ensure!(
            matches!(conflict_res, Err(CchError::ConflictingSendBTCRequest(h)) if h == conflict_hash),
            "CCH #4: concurrent SendBTC on same hash while ReceiveBTC pending must return ConflictingSendBTCRequest; got {conflict_res:?}"
        );
        self.coverage.hit("cch_cross_direction_hash_reserved");

        // Release the gate and confirm ReceiveBTC completes cleanly.
        sim_lnd.set_add_hold_invoice_gate(None, None);
        gate.notify_waiters();
        let recv_order = self.until("CCH-03: ReceiveBTC completes after gate release", |_| {
            tick_rt(&rt, Duration::from_millis(20));
            match recv_rx.try_recv() {
                Ok(res) => Ok(Some(res.map_err(|e| anyhow::anyhow!("ReceiveBTC: {e}"))?)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("ReceiveBTC reply channel closed: {e}")),
            }
        })?;
        ensure!(recv_order.status == CchOrderStatus::Pending);

        crate::oracle::audit_cch_orders(
            &cch_store,
            self.runtime.store(0).ok().as_ref(),
            "cch-tracker-starvation",
        )?;
        token.cancel();
        cch_actor.stop(None);
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        drop(cch_handle);
        self.runtime.note(
            "CCH-03 verified: 100 unpaid orders evicted after TTL and ReceiveBTC does not block CchActor::handle",
        );
        Ok(())
    }

    /// Carry a live ReceiveBTC swap through a re-mined UDT commitment and watchtower settlement.
    pub(super) fn run_seeded_cch_force_close_reorg_probe(&mut self, seed: u64) -> Result<()> {
        use fnn::fiber_types::channel::{OutboundTlcStatus, TlcStatus};
        use fnn::invoice::PreimageStore;
        use lnd_lnrpc::invoice::InvoiceState;
        use rand::Rng;

        use crate::oracle::{ConsistencyOracle, Endpoint};

        let mut rng = super::domain_rng(seed, b"cchreorg");
        let trigger = if super::faults::FaultProfile::from_seed(seed)
            == super::faults::FaultProfile::ChainReorgStress
        {
            rng.random_ratio(2, 3)
        } else {
            rng.random_ratio(1, 3)
        };
        if !trigger {
            return Ok(());
        }

        let a = 0;
        let b = (1..self.runtime.peers.len())
            .find(|&peer| self.runtime.link(a, peer))
            .context("CCH force-close reorg probe needs a connected peer")?;
        let endpoints = [a, b];
        self.start_watchtowers(endpoints)?;
        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[0x3e; 32],
        );
        let ch = self.open_udt_channel(a, b, 100_000, 0, udt_script.clone())?;
        let channel = ch.channel;
        let amount = 10_000;
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let payee_key = Privkey::from([(b + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .udt_type_script(udt_script.clone())
            .payment_hash(payment_hash)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payment_secret(Hash256::from(rng.random::<[u8; 32]>()))
            .expiry_time(Duration::from_secs(72 * 3600))
            .final_expiry_delta(6 * 3600 * 1000)
            .payee_pub_key(payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let fiber_pay_req = invoice.to_string();
        let mut reply = self.runtime.request(b, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("record CCH Fiber hold invoice", |_| {
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let cch_dir = self.runtime.storage_root.join("cch-force-close-reorg");
        let _disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|err| anyhow::anyhow!(err))?;
        let store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|err| anyhow::anyhow!(err))?;
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let wrapped_btc: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let token = CancellationToken::new();
        let tracker = TaskTracker::new();
        let (actor, handle) = rt.block_on(Actor::spawn(
            None,
            CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
            CchArgs {
                config: CchConfig {
                    wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc)?),
                    order_expiry_delta_seconds: 36 * 3600,
                    btc_final_tlc_expiry_delta_blocks: 360,
                    min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
                    ..Default::default()
                },
                tracker: tracker.clone(),
                token: token.clone(),
                network_actor: Some(self.runtime.actor(a)?),
                node_keypair: None,
                store: store.clone(),
                currency: Currency::Fibd,
            },
        ))?;
        self.runtime.store_change_port(a)?.subscribe(actor.clone());
        // Let the empty-store startup recovery process its continuation before accepting orders.
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        actor.send_message(CchMessage::ReceiveBTC(
            ReceiveBTC { fiber_pay_req },
            tx.into(),
        ))?;
        let created = self.until(
            "create live CCH ReceiveBTC order for force-close reorg",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                receive(&mut rx)?
                    .transpose()
                    .map_err(|err| anyhow::anyhow!(err))
            },
        )?;
        ensure!(
            created.payment_hash == payment_hash
                && created.status == CchOrderStatus::Pending
                && matches!(created.incoming_invoice, CchInvoice::Lightning(_))
                && sim_lnd.invoice_state(&payment_hash) == Some(InvoiceState::Open),
            "unexpected initial CCH order for {payment_hash}"
        );

        sim_lnd.accept_invoice(payment_hash);
        self.until(
            "accepted CCH order has a committed hold TLC on both endpoints",
            |s| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = store.get_cch_order(&payment_hash)?;
                ensure!(
                    order.status != CchOrderStatus::Failed,
                    "CCH order {payment_hash} failed before force close: {:?}",
                    order.failure_reason
                );
                let offered = s.runtime.channel(a, &channel).is_some_and(|state| {
                    !state.tlc_state.waiting_ack
                        && state.tlc_state.all_tlcs().any(|tlc| {
                            tlc.payment_hash == payment_hash
                                && tlc.status == TlcStatus::Outbound(OutboundTlcStatus::Committed)
                        })
                });
                let received = s.runtime.channel(b, &channel).is_some_and(|state| {
                    !state.tlc_state.waiting_ack
                        && state
                            .tlc_state
                            .get_committed_received_tlcs()
                            .any(|tlc| tlc.payment_hash == payment_hash)
                });
                Ok((offered
                    && received
                    && order.status == CchOrderStatus::OutgoingInFlight
                    && s.runtime.payment_status(a, payment_hash) == Some(PaymentStatus::Inflight)
                    && s.runtime.store(b)?.get_invoice_status(&payment_hash)
                        == Some(CkbInvoiceStatus::Received)
                    && sim_lnd.invoice_state(&payment_hash) == Some(InvoiceState::Accepted))
                .then_some(()))
            },
        )?;
        self.drain_external_watchtowers()?;

        // Snapshot live UDT balances after funding, before either watchtower can pay out.
        let shared = self.is_shared_external_watchtower();
        let sender_payout = ch.before[0]
            .checked_sub(amount)
            .context("CCH amount exceeds channel balance")?;
        let receiver_payout = ch.before[1] + amount;
        let payouts = if shared {
            vec![(Privkey::from([0x57; 32]), sender_payout + receiver_payout)]
        } else {
            vec![
                (Privkey::from([(a + 1) as u8; 32]), sender_payout),
                (payee_key, receiver_payout),
            ]
        };
        let payouts: Vec<_> = payouts
            .into_iter()
            .map(|(key, expected)| {
                let lock = SimulatedChain::wallet_lock_script(key);
                let before = self.runtime.chain.lock_udt_balance(&lock, &udt_script);
                (lock, before, expected)
            })
            .collect();

        self.runtime.note(format_args!("CCH force-close reorg seed={seed} payment={payment_hash} channel={channel} LND=Accepted Fiber=Inflight"));
        let commitment = self.confirm_force_close(channel, a, b)?;
        let Some(TxStatus::Committed(first_block, ..)) = self.runtime.chain.tx_status(commitment)
        else {
            anyhow::bail!("CCH commitment {commitment} is not confirmed before reorg");
        };
        ensure!(
            self.runtime.chain.reorg_committed_tx(commitment),
            "failed to reorg CCH commitment {commitment}"
        );
        for _ in 0..3 {
            self.step()?;
            tick_rt(&rt, Duration::from_millis(10));
        }
        self.advance_clock_by(10_000);
        ensure!(
            self.runtime.chain.propose_staged_tx(commitment),
            "failed to propose reorged CCH commitment {commitment}"
        );
        self.runtime
            .chain
            .commit_staged_tx(commitment)
            .map_err(|err| anyhow::anyhow!("re-mine CCH commitment {commitment}: {err}"))?;
        let Some(TxStatus::Committed(remined_block, ..)) = self.runtime.chain.tx_status(commitment)
        else {
            anyhow::bail!("CCH commitment {commitment} is not confirmed after reorg");
        };
        ensure!(
            remined_block > first_block,
            "CCH commitment {commitment} re-mined at {remined_block}, first block {first_block}"
        );
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none()
                && self.runtime.payment_status(a, payment_hash) == Some(PaymentStatus::Inflight)
                && self.runtime.store(a)?.get_preimage(&payment_hash).is_none()
                && sim_lnd.invoice_state(&payment_hash) == Some(InvoiceState::Accepted),
            "CCH payment {payment_hash} did not remain in flight through reorg"
        );

        let mut reply = self.runtime.request(b, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("reveal CCH Fiber preimage after reorg", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            receive(&mut reply)?.transpose().map_err(Into::into)
        })?;
        self.drain_external_watchtowers()?;
        self.advance_clock_past(self.clock_ms());
        let spend = self.finish_onchain_close(endpoints, channel, commitment)?;

        self.until("on-chain CCH Fiber payment reconciles", |s| {
            tick_rt(&rt, Duration::from_millis(10));
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain(endpoints)?;
            }
            let fiber_status = s.runtime.payment_status(a, payment_hash);
            ensure!(fiber_status != Some(PaymentStatus::Failed), "CCH outgoing Fiber payment {payment_hash} failed after watchtower settlement {spend}");
            Ok((fiber_status == Some(PaymentStatus::Success)
                && s.runtime.store(a)?.get_preimage(&payment_hash) == Some(preimage)
                && s.runtime.store(b)?.get_invoice_status(&payment_hash) == Some(CkbInvoiceStatus::Paid))
                .then_some(()))
        })?;
        let settled = self.until("on-chain Fiber success settles the CCH LND invoice", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            let order = store.get_cch_order(&payment_hash)?;
            ensure!(
                order.status != CchOrderStatus::Failed,
                "CCH order {payment_hash} failed after on-chain Fiber success: {:?}",
                order.failure_reason
            );
            Ok((order.status == CchOrderStatus::Success).then_some(order))
        })?;
        ensure!(
            settled.payment_preimage == Some(preimage)
                && sim_lnd.settled_preimage(&payment_hash) == Some(preimage)
                && sim_lnd.invoice_state(&payment_hash) == Some(InvoiceState::Settled),
            "CCH order {payment_hash} did not settle LND using the exact on-chain preimage"
        );
        self.wait_payment_actor(a)?;

        let mut deltas = Vec::new();
        for (lock, before, expected) in payouts {
            let after = self.runtime.chain.lock_udt_balance(&lock, &udt_script);
            let delta = after.checked_sub(before);
            if delta != Some(expected) {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "CCH UDT payout mismatch channel={channel} shared={shared} lock={lock}: before={before} after={after} expected_delta={expected}"
                );
            }
            deltas.push(expected);
        }

        token.cancel();
        actor.stop(None);
        tracker.close();
        rt.block_on(handle)?;
        rt.block_on(tracker.wait());
        ensure!(
            !sim_lnd.has_active_invoice_subscriber(&payment_hash),
            "CCH LND invoice subscription survived actor shutdown"
        );
        ConsistencyOracle::audit(
            &self.runtime,
            &[(Endpoint::Public(a), Endpoint::Public(b), payment_hash)],
            &[(Endpoint::Public(a), Endpoint::Public(b), channel)],
        )?;
        self.coverage.hit("chaos_cch_force_close_reorg");
        self.runtime.note(format_args!(
            "CCH force-close reorg settled seed={seed} payment={payment_hash} channel={channel} commitment={commitment}@{first_block}->{remined_block} spend={spend} shared={shared} UDT payouts={deltas:?} Fiber=Success LND=Settled CCH=Success"
        ));
        Ok(())
    }

    /// Carry a live `SendBTC` (Fiber -> BTC) swap through either:
    /// - Variant A (force-close + 1-block reorg + CchActor restart): incoming Fiber channel is
    ///   force-closed and reorged out/re-mined while LND payment is in flight; `CchActor`
    ///   restarts, learns the preimage from `SimLndBackend`, and claims the incoming Fiber hold
    ///   TLC on-chain via watchtower settlement after the reorg.
    /// - Variant B (LND failure + Fiber node & CchActor restart): `SimLndBackend` fails the
    ///   outgoing BTC payment while both the Fiber CCH node and `CchActor` are restarted; after
    ///   recovery `CchActor` cancels the incoming hold invoice and the hold TLC fails back
    ///   cleanly to the payer with zero hung TLCs and intact balances.
    pub(super) fn run_seeded_cch_send_btc_force_close_reorg_probe(
        &mut self,
        seed: u64,
    ) -> Result<()> {
        use rand::Rng;

        let mut rng = super::domain_rng(seed, b"cchsndr0");
        let trigger = if super::faults::FaultProfile::from_seed(seed)
            == super::faults::FaultProfile::ChainReorgStress
        {
            rng.random_ratio(2, 3)
        } else {
            rng.random_ratio(1, 2)
        };
        if !trigger {
            return Ok(());
        }

        let lnd_fail_restart_variant = (seed & 1) == 1;
        let emit_before_cch_restart = rng.random_bool(0.5);
        self.run_cch_send_btc_force_close_reorg_inner(
            seed,
            lnd_fail_restart_variant,
            emit_before_cch_restart,
            "cch-send-btc-force-close-reorg",
            [0x3f; 32],
        )
    }

    /// Deterministic fixture exercising both `SendBTC` (Fiber -> BTC) recovery paths:
    /// 1. Incoming Fiber channel force-close + 1-block reorg + `CchActor` restart + on-chain claim.
    /// 2. LND outgoing payment failure + Fiber CCH node & `CchActor` restart + clean hold cancel.
    pub(super) fn cch_send_btc_force_close_reorg(&mut self, seed: u64) -> Result<()> {
        self.until("SendBTC fixture peers connected", |s| {
            Ok(s.runtime.link(0, 1).then_some(()))
        })?;
        self.run_cch_send_btc_force_close_reorg_inner(
            seed,
            false,
            (seed & 1) == 1,
            "cch-send-btc-fc-reorg-success",
            [0x3f; 32],
        )?;
        self.run_cch_send_btc_force_close_reorg_inner(
            seed ^ 0x55AA_55AA_55AA_55AA,
            true,
            false,
            "cch-send-btc-fc-reorg-lnd-fail",
            [0x40; 32],
        )?;
        Ok(())
    }

    pub(super) fn run_cch_send_btc_force_close_reorg_inner(
        &mut self,
        seed: u64,
        lnd_fail_restart_variant: bool,
        emit_before_cch_restart: bool,
        store_tag: &str,
        udt_args: [u8; 32],
    ) -> Result<()> {
        use fnn::fiber_types::channel::{OutboundTlcStatus, TlcStatus};
        use fnn::invoice::PreimageStore;
        use rand::Rng;

        use crate::oracle::{ConsistencyOracle, Endpoint};

        let mut rng = super::domain_rng(seed, b"cchsndr1");
        let payer = 0;
        let cch_node = (1..self.runtime.peers.len())
            .find(|&peer| self.runtime.link(payer, peer))
            .context("CCH SendBTC force-close reorg probe needs a connected peer")?;
        let endpoints = [payer, cch_node];
        self.start_watchtowers(endpoints)?;

        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &udt_args,
        );
        let ch = self.open_udt_channel(payer, cch_node, 100_000, 0, udt_script.clone())?;
        let channel = ch.channel;

        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let btc_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            payment_hash,
            10_000_000, // 10_000 sats
            24,
            72 * 3600,
            now_secs,
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let cch_dir = self.runtime.storage_root.join(store_tag);
        let _disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|err| anyhow::anyhow!(err))?;
        let store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|err| anyhow::anyhow!(err))?;
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let wrapped_btc: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc)?),
            order_expiry_delta_seconds: 36 * 3600,
            btc_final_tlc_expiry_delta_blocks: 360,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };
        let cch_keypair = fnn::fiber::KeyPair::try_from([(cch_node + 1) as u8; 32].as_slice())
            .map_err(|err| anyhow::anyhow!("cch_node keypair: {err}"))?;

        let token1 = CancellationToken::new();
        let tracker1 = TaskTracker::new();
        let (actor1, handle1) = rt.block_on(Actor::spawn(
            None,
            CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
            CchArgs {
                config: cch_config.clone(),
                tracker: tracker1.clone(),
                token: token1.clone(),
                network_actor: Some(self.runtime.actor(cch_node)?),
                node_keypair: Some(cch_keypair.clone()),
                store: store.clone(),
                currency: Currency::Fibd,
            },
        ))?;
        self.runtime
            .store_change_port(cch_node)?
            .subscribe(actor1.clone());
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        let (tx, mut rx) = tokio::sync::oneshot::channel();
        actor1.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req,
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let created = self.until(
            "create live CCH SendBTC order for force-close reorg",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                receive(&mut rx)?
                    .transpose()
                    .map_err(|err| anyhow::anyhow!(err))
            },
        )?;
        ensure!(
            created.payment_hash == payment_hash && created.status == CchOrderStatus::Pending,
            "unexpected initial SendBTC CCH order for {payment_hash}: status={:?}",
            created.status
        );
        let CchInvoice::Fiber(fiber_invoice) = created.incoming_invoice else {
            anyhow::bail!("expected Fiber incoming invoice for SendBTC order {payment_hash}");
        };
        let incoming_amount = fiber_invoice
            .amount()
            .context("SendBTC Fiber invoice missing amount")?;
        let fiber_pay_req = fiber_invoice.to_string();

        let sent_hash = self.pay(
            payer,
            SendPaymentCommand {
                invoice: Some(fiber_pay_req),
                ..Default::default()
            },
        )?;
        ensure!(
            sent_hash == payment_hash,
            "SendBTC payer payment_hash mismatch: expected {payment_hash}, got {sent_hash}"
        );

        self.until(
            "SendBTC incoming Fiber hold TLC committed and outgoing LND payment in flight",
            |s| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = store.get_cch_order(&payment_hash)?;
                ensure!(
                    order.status != CchOrderStatus::Failed,
                    "SendBTC CCH order {payment_hash} failed prematurely: {:?}",
                    order.failure_reason
                );
                let offered = s.runtime.channel(payer, &channel).is_some_and(|state| {
                    !state.tlc_state.waiting_ack
                        && state.tlc_state.all_tlcs().any(|tlc| {
                            tlc.payment_hash == payment_hash
                                && tlc.status == TlcStatus::Outbound(OutboundTlcStatus::Committed)
                        })
                });
                let received = s.runtime.channel(cch_node, &channel).is_some_and(|state| {
                    !state.tlc_state.waiting_ack
                        && state
                            .tlc_state
                            .get_committed_received_tlcs()
                            .any(|tlc| tlc.payment_hash == payment_hash)
                });
                let lnd_dispatched = sim_lnd
                    .sent_payments()
                    .iter()
                    .any(|(hash, _, _)| *hash == payment_hash)
                    && sim_lnd.has_active_payment_subscriber(&payment_hash);
                Ok((offered
                    && received
                    && lnd_dispatched
                    && order.status == CchOrderStatus::OutgoingInFlight
                    && s.runtime.payment_status(payer, payment_hash)
                        == Some(PaymentStatus::Inflight)
                    && s.runtime.store(cch_node)?.get_invoice_status(&payment_hash)
                        == Some(CkbInvoiceStatus::Received))
                .then_some(()))
            },
        )?;
        self.drain_external_watchtowers()?;

        if lnd_fail_restart_variant {
            // Variant B: LND fails outgoing BTC payment while both CchActor and Fiber cch_node
            // crash and restart. Verify incoming Fiber hold TLC cancels cleanly with zero hung TLCs.
            self.runtime.note(format_args!(
                "CCH SendBTC LND-fail+restart seed={seed} payment={payment_hash} channel={channel}"
            ));
            token1.cancel();
            actor1.stop(None);
            tracker1.close();
            rt.block_on(handle1)?;
            rt.block_on(tracker1.wait());
            ensure!(
                !sim_lnd.has_active_payment_subscriber(&payment_hash),
                "SendBTC LND payment subscription survived first CchActor shutdown"
            );

            self.runtime.crash(cch_node);
            for _ in 0..3 {
                self.step()?;
            }
            sim_lnd.emit_payment_update(
                payment_hash,
                lnd_lnrpc::payment::PaymentStatus::Failed,
                None,
            );
            self.runtime.restart(cch_node);
            self.until("SendBTC cch_node restarted and channel online", |s| {
                Ok((s.runtime.node_available(cch_node)
                    && s.runtime.channel_online(payer, cch_node, &channel))
                .then_some(()))
            })?;

            let token2 = CancellationToken::new();
            let tracker2 = TaskTracker::new();
            let (actor2, handle2) = rt.block_on(Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker2.clone(),
                    token: token2.clone(),
                    network_actor: Some(self.runtime.actor(cch_node)?),
                    node_keypair: Some(cch_keypair),
                    store: store.clone(),
                    currency: Currency::Fibd,
                },
            ))?;
            self.runtime
                .store_change_port(cch_node)?
                .subscribe(actor2.clone());

            let failed_order = self.until(
                "SendBTC LND failure cancels incoming Fiber hold TLC and fails payer payment",
                |s| {
                    tick_rt(&rt, Duration::from_millis(10));
                    let order = store.get_cch_order(&payment_hash)?;
                    ensure!(
                        order.status != CchOrderStatus::Success,
                        "SendBTC order {payment_hash} unexpectedly succeeded after LND Failed"
                    );
                    let payer_failed = s.runtime.payment_status(payer, payment_hash)
                        == Some(PaymentStatus::Failed);
                    let invoice_cancelled =
                        s.runtime.store(cch_node)?.get_invoice_status(&payment_hash)
                            == Some(CkbInvoiceStatus::Cancelled);
                    let no_hung_tlcs = [payer, cch_node].into_iter().all(|node| {
                        s.runtime.channel(node, &channel).is_some_and(|state| {
                            !state.tlc_state.waiting_ack && !state.any_tlc_pending()
                        })
                    });
                    Ok((order.status == CchOrderStatus::Failed
                        && order.payment_preimage.is_none()
                        && payer_failed
                        && invoice_cancelled
                        && no_hung_tlcs)
                        .then_some(order))
                },
            )?;
            self.wait_payment_actor(payer)?;

            let payer_bal = self
                .runtime
                .channel(payer, &channel)
                .context("payer channel missing after SendBTC cancel")?
                .get_local_balance();
            let cch_bal = self
                .runtime
                .channel(cch_node, &channel)
                .context("cch_node channel missing after SendBTC cancel")?
                .get_local_balance();
            ensure!(
                payer_bal == ch.before[0] && cch_bal == ch.before[1],
                "SendBTC cancel balance mismatch: payer={payer_bal} (expected {}) cch={cch_bal} (expected {})",
                ch.before[0],
                ch.before[1]
            );

            token2.cancel();
            actor2.stop(None);
            tracker2.close();
            rt.block_on(handle2)?;
            rt.block_on(tracker2.wait());
            ensure!(
                !sim_lnd.has_active_payment_subscriber(&payment_hash),
                "SendBTC LND payment subscription survived second CchActor shutdown"
            );
            ConsistencyOracle::audit(
                &self.runtime,
                &[(
                    Endpoint::Public(payer),
                    Endpoint::Public(cch_node),
                    payment_hash,
                )],
                &[],
            )?;
            self.coverage.hit("chaos_cch_send_btc_force_close_reorg");
            self.runtime.note(format_args!(
                "CCH SendBTC LND-fail+restart verified seed={seed} payment={payment_hash} channel={channel} status={:?} payer=Failed invoice=Cancelled",
                failed_order.status
            ));
            return Ok(());
        }

        // Variant A: Incoming Fiber channel force-close + 1-block reorg + CchActor restart +
        // LND Succeeded preimage reveal -> on-chain watchtower claim.
        let shared = self.is_shared_external_watchtower();
        let payer_payout = ch.before[0]
            .checked_sub(incoming_amount)
            .context("SendBTC amount exceeds channel balance")?;
        let cch_payout = ch.before[1] + incoming_amount;
        let payouts = if shared {
            vec![(Privkey::from([0x57; 32]), payer_payout + cch_payout)]
        } else {
            vec![
                (Privkey::from([(payer + 1) as u8; 32]), payer_payout),
                (Privkey::from([(cch_node + 1) as u8; 32]), cch_payout),
            ]
        };
        let payouts: Vec<_> = payouts
            .into_iter()
            .map(|(key, expected)| {
                let lock = SimulatedChain::wallet_lock_script(key);
                let before = self.runtime.chain.lock_udt_balance(&lock, &udt_script);
                (lock, before, expected)
            })
            .collect();

        self.runtime.note(format_args!(
            "CCH SendBTC force-close reorg seed={seed} payment={payment_hash} channel={channel} amount={incoming_amount} emit_before_restart={emit_before_cch_restart}"
        ));
        let commitment = self.confirm_force_close(channel, payer, cch_node)?;
        let Some(TxStatus::Committed(first_block, ..)) = self.runtime.chain.tx_status(commitment)
        else {
            anyhow::bail!("SendBTC commitment {commitment} is not confirmed before reorg");
        };
        ensure!(
            self.runtime.chain.reorg_committed_tx(commitment),
            "failed to reorg SendBTC commitment {commitment}"
        );
        for _ in 0..3 {
            self.step()?;
            tick_rt(&rt, Duration::from_millis(10));
        }
        self.advance_clock_by(10_000);
        ensure!(
            self.runtime.chain.propose_staged_tx(commitment),
            "failed to propose reorged SendBTC commitment {commitment}"
        );
        self.runtime
            .chain
            .commit_staged_tx(commitment)
            .map_err(|err| anyhow::anyhow!("re-mine SendBTC commitment {commitment}: {err}"))?;
        let Some(TxStatus::Committed(remined_block, ..)) = self.runtime.chain.tx_status(commitment)
        else {
            anyhow::bail!("SendBTC commitment {commitment} is not confirmed after reorg");
        };
        ensure!(
            remined_block > first_block,
            "SendBTC commitment {commitment} re-mined at {remined_block}, first block {first_block}"
        );
        ensure!(
            self.runtime.chain.commitment_spend(commitment).is_none()
                && self.runtime.payment_status(payer, payment_hash)
                    == Some(PaymentStatus::Inflight)
                && self
                    .runtime
                    .store(payer)?
                    .get_preimage(&payment_hash)
                    .is_none()
                && store.get_cch_order(&payment_hash)?.status == CchOrderStatus::OutgoingInFlight,
            "SendBTC payment {payment_hash} did not remain in flight through reorg"
        );

        // Restart CchActor around LND preimage learning to exercise durable OutgoingInFlight recovery.
        token1.cancel();
        actor1.stop(None);
        tracker1.close();
        rt.block_on(handle1)?;
        rt.block_on(tracker1.wait());
        ensure!(
            !sim_lnd.has_active_payment_subscriber(&payment_hash),
            "SendBTC LND payment subscription survived CchActor restart shutdown"
        );

        if emit_before_cch_restart {
            sim_lnd.emit_payment_update(
                payment_hash,
                lnd_lnrpc::payment::PaymentStatus::Succeeded,
                Some(preimage),
            );
        }

        let token2 = CancellationToken::new();
        let tracker2 = TaskTracker::new();
        let (actor2, handle2) = rt.block_on(Actor::spawn(
            None,
            CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
            CchArgs {
                config: cch_config,
                tracker: tracker2.clone(),
                token: token2.clone(),
                network_actor: Some(self.runtime.actor(cch_node)?),
                node_keypair: Some(cch_keypair),
                store: store.clone(),
                currency: Currency::Fibd,
            },
        ))?;
        self.runtime
            .store_change_port(cch_node)?
            .subscribe(actor2.clone());

        if !emit_before_cch_restart {
            self.until(
                "restarted CchActor re-subscribed to LND track_payment_v2",
                |_| {
                    tick_rt(&rt, Duration::from_millis(10));
                    Ok(sim_lnd
                        .has_active_payment_subscriber(&payment_hash)
                        .then_some(()))
                },
            )?;
            sim_lnd.emit_payment_update(
                payment_hash,
                lnd_lnrpc::payment::PaymentStatus::Succeeded,
                Some(preimage),
            );
        }

        self.until(
            "restarted CchActor learns preimage and settles incoming Fiber hold invoice",
            |s| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = store.get_cch_order(&payment_hash)?;
                ensure!(
                    order.status != CchOrderStatus::Failed,
                    "SendBTC order {payment_hash} failed after LND Succeeded: {:?}",
                    order.failure_reason
                );
                Ok((order.payment_preimage == Some(preimage)
                    && matches!(
                        order.status,
                        CchOrderStatus::OutgoingSuccess | CchOrderStatus::Success
                    )
                    && s.runtime.store(cch_node)?.get_preimage(&payment_hash) == Some(preimage))
                .then_some(()))
            },
        )?;

        self.drain_external_watchtowers()?;
        self.advance_clock_past(self.clock_ms());
        let spend = self.finish_onchain_close(endpoints, channel, commitment)?;

        self.until("on-chain SendBTC Fiber payment reconciles", |s| {
            tick_rt(&rt, Duration::from_millis(10));
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain(endpoints)?;
            }
            let fiber_status = s.runtime.payment_status(payer, payment_hash);
            ensure!(
                fiber_status != Some(PaymentStatus::Failed),
                "SendBTC payer Fiber payment {payment_hash} failed after watchtower settlement {spend}"
            );
            Ok((fiber_status == Some(PaymentStatus::Success)
                && s.runtime.store(payer)?.get_preimage(&payment_hash) == Some(preimage)
                && s.runtime.store(cch_node)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid))
            .then_some(()))
        })?;

        let settled = self.until(
            "SendBTC CCH order reaches Success after on-chain claim",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = store.get_cch_order(&payment_hash)?;
                ensure!(
                    order.status != CchOrderStatus::Failed,
                    "SendBTC order {payment_hash} failed after on-chain Fiber claim: {:?}",
                    order.failure_reason
                );
                Ok((order.status == CchOrderStatus::Success).then_some(order))
            },
        )?;
        ensure!(
            settled.payment_preimage == Some(preimage),
            "SendBTC order {payment_hash} settled without matching preimage"
        );
        self.wait_payment_actor(payer)?;

        let mut deltas = Vec::new();
        for (lock, before, expected) in payouts {
            let after = self.runtime.chain.lock_udt_balance(&lock, &udt_script);
            let delta = after.checked_sub(before);
            if delta != Some(expected) {
                self.coverage
                    .record_never_violation("never:balance_conservation_violation");
                anyhow::bail!(
                    "SendBTC UDT payout mismatch channel={channel} shared={shared} lock={lock}: before={before} after={after} expected_delta={expected}"
                );
            }
            deltas.push(expected);
        }

        token2.cancel();
        actor2.stop(None);
        tracker2.close();
        rt.block_on(handle2)?;
        rt.block_on(tracker2.wait());
        ensure!(
            !sim_lnd.has_active_payment_subscriber(&payment_hash),
            "SendBTC LND payment subscription survived final CchActor shutdown"
        );
        ConsistencyOracle::audit(
            &self.runtime,
            &[(
                Endpoint::Public(payer),
                Endpoint::Public(cch_node),
                payment_hash,
            )],
            &[(Endpoint::Public(payer), Endpoint::Public(cch_node), channel)],
        )?;
        self.coverage.hit("chaos_cch_send_btc_force_close_reorg");
        self.runtime.note(format_args!(
            "CCH SendBTC force-close reorg settled seed={seed} payment={payment_hash} channel={channel} commitment={commitment}@{first_block}->{remined_block} spend={spend} shared={shared} UDT payouts={deltas:?} Fiber=Success LND=Succeeded CCH=Success"
        ));
        Ok(())
    }

    /// Seeded Swarm chaos probe exercising CCH-02 (cross-backend `PaymentChanged` source isolation)
    /// and CCH-03 (eviction of stale unpaid tracker reservations so 100 unpaid orders cannot starve
    /// legitimate swaps for 36h).
    pub(super) fn run_seeded_cch_chaos_probe(&mut self, seed: u64) -> Result<()> {
        use rand::{rngs::StdRng, Rng, SeedableRng};

        let mut rng = StdRng::seed_from_u64(seed ^ 0x4343_4832_4343_4833);

        // CCH-02 & CCH-03 chaos probe on live node 0.
        let node0_actor = self.runtime.actor(0)?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let root = tempfile::tempdir()?;
        let cch_dir = root.path().join("cch_chaos_probe");
        let cch_disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let wrapped_btc_json: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc_json)?),
            order_expiry_delta_seconds: 36 * 3600,
            ckb_final_tlc_expiry_delta_seconds: 60 * 3600,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };
        let token = CancellationToken::new();
        let tracker = TaskTracker::new();
        let node0_keypair = fnn::fiber::KeyPair::try_from([1u8; 32].as_slice())
            .map_err(|e| anyhow::anyhow!("node0 keypair: {e}"))?;

        let (cch_actor, cch_handle) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker.clone(),
                    token: token.clone(),
                    network_actor: Some(node0_actor),
                    node_keypair: Some(node0_keypair),
                    store: cch_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        // CCH-02: Create a SendBTC order, accept incoming Fiber hold invoice, then inject a
        // conflicting Fiber PaymentSession(Failed) with the same payment_hash.
        let mut active_preimage = [0u8; 32];
        rng.fill(&mut active_preimage);
        let active_hash: Hash256 = HashAlgorithm::Sha256
            .hash(Hash256::from(active_preimage))
            .into();
        let now_secs = fnn::now_timestamp_as_millis_u64() / 1_000;
        let btc_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            active_hash,
            10_000_000,
            24,
            72 * 3600,
            now_secs,
        );
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req,
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let active_order = self.until("chaos CCH-02: SendBTC created", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            match rx.try_recv() {
                Ok(res) => Ok(Some(res.map_err(|e| anyhow::anyhow!("SendBTC: {e}"))?)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("SendBTC channel closed: {e}")),
            }
        })?;
        ensure!(active_order.status == CchOrderStatus::Pending);

        // Bug #56 live probe: race a conflicting `SendBTC` RPC for `active_hash` against a live
        // Fiber `InvoiceChanged(Received)` event in the same tick; the conflicting RPC must be
        // rejected without dropping the live `Received` transition / LND dispatch.
        let conflicting_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            active_hash,
            10_000_000,
            24,
            72 * 3600 + 60,
            now_secs,
        );
        let (dup_tx, mut dup_rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: conflicting_pay_req,
                currency: Currency::Fibd,
            },
            dup_tx.into(),
        ))?;
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash: active_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Received,
                failure_reason: None,
            },
        ))?;
        let dup_res = self.until("chaos Bug #56: conflicting SendBTC replies", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            match dup_rx.try_recv() {
                Ok(res) => Ok(Some(res)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("Bug #56 dup SendBTC closed: {e}")),
            }
        })?;
        ensure!(
            dup_res.is_err(),
            "Bug #56 probe: conflicting SendBTC unexpectedly succeeded"
        );
        self.until("chaos CCH-02 / Bug #56: LND send_payment_v2 dispatched", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            Ok((!sim_lnd.sent_payments().is_empty()).then_some(()))
        })?;
        self.coverage
            .hit("cch_send_btc_duplicate_rpc_preserves_invoice_event");

        let bogus_session = fnn::fiber_types::PaymentSession {
            request: fnn::fiber_types::SendPaymentData {
                target_pubkey: Privkey::from([8u8; 32]).pubkey(),
                amount: 10_000,
                payment_hash: active_hash,
                invoice: None,
                final_tlc_expiry_delta: 6 * 3600 * 1000,
                tlc_expiry_limit: 24 * 3600 * 1000,
                timeout: None,
                max_fee_amount: None,
                max_parts: None,
                keysend: false,
                udt_type_script: None,
                preimage: None,
                custom_records: None,
                allow_self_payment: false,
                hop_hints: vec![],
                router: vec![],
                allow_mpp: false,
                dry_run: false,
                trampoline_hops: None,
                trampoline_context: None,
                upstream_tlc_key: None,
            },
            last_error: Some("chaos cross-backend Fiber failure".to_string()),
            last_error_code: None,
            try_limit: 1,
            status: PaymentStatus::Failed,
            created_at: now_secs * 1000,
            last_updated_at: now_secs * 1000,
            cached_attempts: vec![],
        };
        cch_actor.send_message(CchMessage::StoreChangeEvent(
            StoreChange::PutPaymentSession {
                payment_hash: active_hash,
                payment_session: bogus_session,
                payment_preimage: None,
            },
        ))?;
        for _ in 0..6 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        let checked_order = cch_store
            .get_cch_order(&active_hash)
            .map_err(|e| anyhow::anyhow!(e))?;
        ensure!(
            checked_order.status != CchOrderStatus::Failed,
            "chaos CCH-02: Fiber PaymentChanged(Failed) wrongly failed SendBTC order"
        );

        // CCH-03 (#13): Fill the remaining 99 tracker slots with unpaid SendBTC orders, advance
        // virtual clock past 15 minutes, verify open Fiber invoices are NOT blindly evicted
        // (101st rejected with LndPaymentTrackerCapacityExceeded), then cancel one Fiber invoice
        // and verify the 101st valid order succeeds.
        let mut first_flood_hash = Hash256::default();
        for idx in 0u16..99 {
            let mut preimage = [0u8; 32];
            rng.fill(&mut preimage);
            let hash: Hash256 = HashAlgorithm::Sha256.hash(Hash256::from(preimage)).into();
            if idx == 0 {
                first_flood_hash = hash;
            }
            let pay_req = build_simulated_bolt11_invoice(
                Currency::Fibd,
                hash,
                10_000_000,
                24,
                72 * 3600,
                now_secs,
            );
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor.send_message(CchMessage::SendBTC(
                SendBTC {
                    btc_pay_req: pay_req,
                    currency: Currency::Fibd,
                },
                tx.into(),
            ))?;
            self.until("chaos CCH-03: unpaid flood SendBTC created", |_| {
                tick_rt(&rt, Duration::from_millis(5));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(
                        res.map_err(|e| anyhow::anyhow!("SendBTC #{idx}: {e}"))?,
                    )),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("SendBTC #{idx} closed: {e}")),
                }
            })?;
        }

        let extra_mins: u64 = rng.random_range(16..=25);
        self.advance_clock_by(extra_mins * 60 * 1_000);
        let mut valid_preimage = [0u8; 32];
        rng.fill(&mut valid_preimage);
        let valid_hash: Hash256 = HashAlgorithm::Sha256
            .hash(Hash256::from(valid_preimage))
            .into();
        let valid_now = fnn::now_timestamp_as_millis_u64() / 1_000;
        let valid_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            valid_hash,
            10_000_000,
            24,
            72 * 3600,
            valid_now,
        );
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: valid_pay_req.clone(),
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let overflow_res =
            self.until("chaos CCH-03: 101st SendBTC rejected at capacity", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(res)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("SendBTC #101 closed: {e}")),
                }
            })?;
        ensure!(
            matches!(
                overflow_res,
                Err(CchError::LndPaymentTrackerCapacityExceeded(_))
            ),
            "chaos CCH-03 (#13): SendBTC with 100 open Fiber invoices must reject 101st with LndPaymentTrackerCapacityExceeded; got {overflow_res:?}"
        );
        self.coverage.hit("cch_send_btc_open_invoice_protected");

        // Cancel one open SendBTC Fiber invoice and verify the 101st SendBTC now succeeds.
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash: first_flood_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Cancelled,
                failure_reason: None,
            },
        ))?;
        self.until("chaos CCH-03: cancelled SendBTC releases slot", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            let order = cch_store
                .get_cch_order(&first_flood_hash)
                .map_err(|e| anyhow::anyhow!(e))?;
            Ok((order.status == CchOrderStatus::Failed).then_some(()))
        })?;
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: valid_pay_req,
                currency: Currency::Fibd,
            },
            tx.into(),
        ))?;
        let admitted = self.until(
            "chaos CCH-03: 101st valid SendBTC admitted after cancel",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(res.map_err(|e| {
                        anyhow::anyhow!(
                            "chaos CCH-03: 101st valid SendBTC failed after cancel: {e}"
                        )
                    })?)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("SendBTC #101 retry closed: {e}")),
                }
            },
        )?;
        ensure!(admitted.status == CchOrderStatus::Pending);

        // Pillar 2 (External Async Delay & Out-of-Order LND Stream Queue):
        // Hold a ReceiveBTC `Accepted` notification in SimLndBackend's deterministic delay queue
        // while an opposite-direction `SendBTC` call and out-of-order `track_payment_v2` stream
        // updates (`Succeeded` reordered before `InFlight`) execute concurrently.
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash: valid_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Cancelled,
                failure_reason: None,
            },
        ))?;
        self.until(
            "chaos CCH-delay: release slot for concurrent opposite-direction SendBTC",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = cch_store
                    .get_cch_order(&valid_hash)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok((order.status == CchOrderStatus::Failed).then_some(()))
            },
        )?;

        let peer_idx = (1..self.runtime.peers.len())
            .find(|&b| self.runtime.link(0, b))
            .unwrap_or(1);
        let _udt_ch = self.open_udt_channel(0, peer_idx, 100_000, 0, udt_script.clone())?;
        self.step()?;

        let mut recv_preimage_bytes = [0u8; 32];
        let mut recv_secret_bytes = [0u8; 32];
        rng.fill(&mut recv_preimage_bytes);
        rng.fill(&mut recv_secret_bytes);
        let recv_preimage = Hash256::from(recv_preimage_bytes);
        let recv_hash: Hash256 = HashAlgorithm::Sha256.hash(recv_preimage).into();
        let recv_payee_key = Privkey::from([(peer_idx + 1) as u8; 32]);
        let recv_fiber_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(10_000))
            .udt_type_script(udt_script.clone())
            .payment_hash(recv_hash)
            .hash_algorithm(HashAlgorithm::Sha256)
            .payment_secret(Hash256::from(recv_secret_bytes))
            .expiry_time(Duration::from_secs(72 * 3600))
            .final_expiry_delta(6 * 3600 * 1000)
            .payee_pub_key(recv_payee_key.pubkey().into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &recv_payee_key.0))?;
        // Arm an ambiguous `add_hold_invoice` error AFTER LND commits the invoice so production
        // `CchActor::create_or_recover_lnd_invoice` must recover via `lookup_invoice`.
        sim_lnd
            .state
            .lock()
            .unwrap()
            .fail_next_add_hold_invoice_after_commit =
            Some("simulated ambiguous LND add_hold_invoice timeout after commit".to_string());
        let (rtx, mut rrx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::ReceiveBTC(
            ReceiveBTC {
                fiber_pay_req: recv_fiber_invoice.to_string(),
            },
            rtx.into(),
        ))?;
        let recv_order = self.until("chaos CCH-delay: ReceiveBTC created", |_| {
            tick_rt(&rt, Duration::from_millis(10));
            match rrx.try_recv() {
                Ok(res) => Ok(Some(res.map_err(|e| anyhow::anyhow!("ReceiveBTC: {e}"))?)),
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                Err(e) => Err(anyhow::anyhow!("ReceiveBTC closed: {e}")),
            }
        })?;
        ensure!(recv_order.status == CchOrderStatus::Pending);
        self.coverage.hit("cch_ambiguous_add_hold_invoice_recovered");
        // Exercise `CchMessage::ReconcileFiberPayments` against live pending orders.
        let _ = cch_actor.send_message(CchMessage::ReconcileFiberPayments);
        tick_rt(&rt, Duration::from_millis(10));
        self.until(
            "chaos CCH-delay: ReceiveBTC invoice subscriber active",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                Ok(sim_lnd
                    .has_active_invoice_subscriber(&recv_hash)
                    .then_some(()))
            },
        )?;

        let delay_ticks: u64 = rng.random_range(3..=6);
        sim_lnd.set_reorder_events(true);
        sim_lnd.set_invoice_delay(recv_hash, delay_ticks);
        sim_lnd.accept_invoice(recv_hash);
        ensure!(
            sim_lnd.pending_event_count() >= 1,
            "SimLndBackend delay queue must hold Accepted notification for {delay_ticks} ticks"
        );
        for _ in 0..3 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        ensure!(
            cch_store
                .get_cch_order(&recv_hash)
                .map_err(|e| anyhow::anyhow!(e))?
                .status
                == CchOrderStatus::Pending,
            "ReceiveBTC order advanced before delayed Accepted notification was flushed"
        );

        // While ReceiveBTC `Accepted` is held in the delay queue, run a concurrent opposite-
        // direction `SendBTC` call with delayed/reordered `track_payment_v2` stream events.
        let mut opp_preimage_bytes = [0u8; 32];
        rng.fill(&mut opp_preimage_bytes);
        let opp_preimage = Hash256::from(opp_preimage_bytes);
        let opp_hash: Hash256 = HashAlgorithm::Sha256.hash(opp_preimage).into();
        let opp_now = fnn::now_timestamp_as_millis_u64() / 1_000;
        let opp_pay_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            opp_hash,
            10_000_000,
            24,
            72 * 3600,
            opp_now,
        );
        sim_lnd.set_payment_delay(opp_hash, 2);
        let (otx, mut orx) = tokio::sync::oneshot::channel();
        cch_actor.send_message(CchMessage::SendBTC(
            SendBTC {
                btc_pay_req: opp_pay_req,
                currency: Currency::Fibd,
            },
            otx.into(),
        ))?;
        let opp_order = self.until(
            "chaos CCH-delay: concurrent opposite SendBTC created",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match orx.try_recv() {
                    Ok(res) => Ok(Some(
                        res.map_err(|e| anyhow::anyhow!("concurrent SendBTC: {e}"))?,
                    )),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("concurrent SendBTC closed: {e}")),
                }
            },
        )?;
        ensure!(opp_order.status == CchOrderStatus::Pending);

        // First notify CCH that the incoming Fiber invoice is Received so LndTrackerActor
        // subscribes to `track_payment_v2` for `opp_hash`, then enqueue out-of-order `InFlight`
        // and `Succeeded` updates (with `reorder_events = true`, `Succeeded` is delivered BEFORE
        // `InFlight` when flushed).
        // Arm a one-shot LND gRPC `Unavailable` fault on `track_payment_v2` so `PaymentTracker`
        // must hit its real retry backoff loop and re-subscribe cleanly.
        sim_lnd.arm_fail_next_track_payment("simulated transient LND track_payment_v2 unavailable");
        cch_actor.send_message(CchMessage::TrackingEvent(
            CchTrackingEvent::InvoiceChanged {
                payment_hash: opp_hash,
                source: InvoiceSource::Fiber,
                status: CkbInvoiceStatus::Received,
                failure_reason: None,
            },
        ))?;
        self.until(
            "chaos CCH-delay: SendBTC subscribed to track_payment_v2 after Unavailable retry",
            |_| {
                tick_rt(&rt, Duration::from_secs(2));
                Ok(sim_lnd.has_payment_subscriber(&opp_hash).then_some(()))
            },
        )?;
        ensure!(
            sim_lnd.rpc_faults_injected() >= 1,
            "expected SimLndBackend to inject at least one track_payment_v2 Unavailable fault"
        );
        self.coverage.hit("cch_lnd_rpc_unavailable_recovered");
        // First deliver a forged-preimage `PaymentChanged(Success)` directly to `CchActor` and
        // verify `CchOrderStateMachine` rejects `PreimageHashMismatch` without recording the bad
        // preimage (keeping `PaymentTracker`'s LND stream alive for the reordered delivery below).
        let mut forged_bytes: [u8; 32] = opp_preimage.into();
        forged_bytes[0] ^= 0xff;
        let forged_event = fnn::cch::map_lnd_payment_changed_event(lnd_lnrpc::Payment {
            payment_hash: hex::encode(opp_hash.as_ref()),
            payment_preimage: hex::encode(forged_bytes),
            status: lnd_lnrpc::payment::PaymentStatus::Succeeded as i32,
            ..Default::default()
        })
        .map_err(|e| anyhow::anyhow!(e))?;
        cch_actor.send_message(CchMessage::TrackingEvent(forged_event))?;
        for _ in 0..4 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        let opp_before_real = cch_store
            .get_cch_order(&opp_hash)
            .map_err(|e| anyhow::anyhow!(e))?;
        ensure!(
            opp_before_real.payment_preimage.is_none(),
            "CchOrderStateMachine accepted forged LND preimage for {opp_hash}: {:?}",
            opp_before_real.payment_preimage
        );
        self.coverage.hit("cch_lnd_forged_preimage_rejected");

        sim_lnd.emit_payment_update(opp_hash, lnd_lnrpc::payment::PaymentStatus::InFlight, None);
        sim_lnd.emit_payment_update(
            opp_hash,
            lnd_lnrpc::payment::PaymentStatus::Succeeded,
            Some(opp_preimage),
        );

        let mut flushed_total = 0usize;
        for _ in 0..(delay_ticks + 4) {
            flushed_total += sim_lnd.tick_events();
            tick_rt(&rt, Duration::from_millis(15));
        }
        ensure!(
            flushed_total >= 3 && sim_lnd.pending_event_count() == 0,
            "SimLndBackend delayed/reordered queue did not drain cleanly (flushed={flushed_total}, pending={})",
            sim_lnd.pending_event_count()
        );
        let recv_after = self.until(
            "chaos CCH-delay: ReceiveBTC advanced after delayed Accepted",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = cch_store
                    .get_cch_order(&recv_hash)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok((order.status != CchOrderStatus::Pending).then_some(order))
            },
        )?;
        ensure!(
            recv_after.status != CchOrderStatus::Pending,
            "ReceiveBTC remained Pending after delayed Accepted flush"
        );
        let opp_after = self.until(
            "chaos CCH-delay: SendBTC reached terminal state after reordered Succeeded->InFlight",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                let order = cch_store
                    .get_cch_order(&opp_hash)
                    .map_err(|e| anyhow::anyhow!(e))?;
                Ok((order.status == CchOrderStatus::OutgoingSuccess
                    || order.status == CchOrderStatus::Success)
                    .then_some(order))
            },
        )?;
        ensure!(
            opp_after.payment_preimage == Some(opp_preimage),
            "SendBTC did not record preimage after reordered Succeeded->InFlight stream events: {:?}",
            opp_after.status
        );
        self.coverage.hit("cch_lnd_delayed_reordered_stream_events");

        // Pillar 3 (Permanent LND send_payment_v2 failure -> CancelFiberIncomingInvoiceExecutor):
        // Create a fresh SendBTC order, arm a permanent `InvalidArgument` error on `send_payment_v2`,
        // notify `InvoiceChanged(Received)` on the Fiber side, and verify `CchActor` cancels the
        // incoming Fiber hold invoice and transitions the order to `Failed` with zero preimage leak.
        {
            let mut fail_pre = [0u8; 32];
            rng.fill(&mut fail_pre);
            let fail_hash: Hash256 = HashAlgorithm::Sha256.hash(Hash256::from(fail_pre)).into();
            let fail_btc_req = build_simulated_bolt11_invoice(
                Currency::Fibd,
                fail_hash,
                10_000_000,
                24,
                72 * 3600,
                fnn::now_timestamp_as_millis_u64() / 1_000,
            );
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor.send_message(CchMessage::SendBTC(
                SendBTC {
                    btc_pay_req: fail_btc_req,
                    currency: Currency::Fibd,
                },
                tx.into(),
            ))?;
            let created = self.until("chaos CCH perm-fail SendBTC created", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(
                        res.map_err(|e| anyhow::anyhow!("perm-fail SendBTC: {e}"))?,
                    )),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("perm-fail SendBTC closed: {e}")),
                }
            })?;
            ensure!(created.status == CchOrderStatus::Pending);
            sim_lnd.arm_fail_next_send_payment(tonic::Status::invalid_argument(
                "simulated permanent LND send_payment_v2 rejection",
            ));
            cch_actor.send_message(CchMessage::TrackingEvent(
                CchTrackingEvent::InvoiceChanged {
                    payment_hash: fail_hash,
                    source: InvoiceSource::Fiber,
                    status: CkbInvoiceStatus::Received,
                    failure_reason: None,
                },
            ))?;
            self.until(
                "chaos CCH perm-fail SendBTC cancels Fiber hold invoice",
                |s| {
                    tick_rt(&rt, Duration::from_millis(10));
                    let ord = cch_store
                        .get_cch_order(&fail_hash)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    let inv_cancelled = s.runtime.store(0)?.get_invoice_status(&fail_hash)
                        == Some(CkbInvoiceStatus::Cancelled);
                    Ok((ord.status == CchOrderStatus::Failed && inv_cancelled).then_some(()))
                },
            )?;
            self.coverage
                .hit("cch_send_btc_permanent_lnd_fail_cancels_fiber_invoice");
        }

        token.cancel();
        cch_actor.stop(None);
        rt.block_on(async {
            let _ = tokio::time::timeout(Duration::from_millis(500), cch_handle).await;
        });
        // Exercise real SQLite WAL power-loss crash recovery on `CchOrderStore` and verify the
        // persisted `opp_hash` order + preimage survive intact with zero intent corruption.
        let _ = cch_disk.begin_power_loss();
        drop(rt);
        drop(cch_store);
        let _ = cch_disk.complete_power_loss();
        cch_disk.clear();
        let recovered_cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let recovered_opp = recovered_cch_store
            .get_cch_order(&opp_hash)
            .map_err(|e| anyhow::anyhow!("CchOrder missing after WAL power-loss recovery: {e}"))?;
        ensure!(
            recovered_opp.payment_preimage == Some(opp_preimage),
            "CchOrder preimage lost after WAL power-loss recovery: {:?}",
            recovered_opp.status
        );
        crate::oracle::audit_cch_orders(
            &recovered_cch_store,
            self.runtime.store(0).ok().as_ref(),
            "cch-chaos-probe-recovered",
        )?;
        self.coverage.hit("cch_sqlite_power_loss_recovered");
        self.coverage.hit("chaos_cch_source_and_tracker_eviction");
        self.run_seeded_cch_restart_accepted_probe(seed)?;
        Ok(())
    }

    /// PR #1798 Issue #5 regression:
    /// Restarting `CchActor` with a persisted `IncomingAccepted` `ReceiveBTC` order must restore
    /// its accepted status in `LndTrackerActor` so capacity pressure after
    /// `UNPAID_TRACKER_RESERVATION_TTL_SECS` (15 min) never evicts it as unpaid, and subsequent
    /// LND invoice updates on `SimLndBackend` are still received and advance the order cleanly.
    pub(super) fn cch_restart_accepted_eviction(&mut self) -> Result<()> {
        self.run_cch_restart_accepted_eviction_inner(1, 1, 16, 0xA5A5_0005, false)
    }

    /// Derived-RNG Swarm chaos probe for PR #1798 Issue #5: restarts `CchActor` with a random mix
    /// of `Pending` and `IncomingAccepted` incoming Lightning (`ReceiveBTC`) orders, advances the
    /// virtual clock past `UNPAID_TRACKER_RESERVATION_TTL_SECS`, applies capacity pressure beyond
    /// `MAX_TRACKED_INVOICES` (100), and verifies `Pending` orders may be evicted while
    /// `IncomingAccepted` orders are NEVER evicted and remain subscribed.
    fn run_seeded_cch_restart_accepted_probe(&mut self, seed: u64) -> Result<()> {
        use rand::{rngs::StdRng, Rng, SeedableRng};

        let mut rng = StdRng::seed_from_u64(seed ^ 0x4343_4835_5245_5354);
        let num_accepted: usize = rng.random_range(1..=4);
        let num_pending: usize = rng.random_range(1..=4);
        let ttl_advance_mins: u64 = rng.random_range(16..=25);
        self.run_cch_restart_accepted_eviction_inner(
            num_accepted,
            num_pending,
            ttl_advance_mins,
            seed ^ 0x4343_4835_5245_5354,
            true,
        )?;
        self.coverage.hit("cch_restart_accepted_under_pressure");
        Ok(())
    }

    fn run_cch_restart_accepted_eviction_inner(
        &mut self,
        num_accepted: usize,
        num_pending: usize,
        ttl_advance_mins: u64,
        rng_seed: u64,
        is_swarm_probe: bool,
    ) -> Result<()> {
        use rand::{rngs::StdRng, Rng, SeedableRng};

        const MAX_TRACKED_INVOICES: usize = 100;
        ensure!(
            num_accepted >= 1 && num_accepted + num_pending < MAX_TRACKED_INVOICES,
            "invalid CCH restart probe counts: accepted={num_accepted} pending={num_pending}"
        );

        let mut rng = StdRng::seed_from_u64(rng_seed);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()?;
        let root = tempfile::tempdir()?;
        let cch_dir = root.path().join("cch_restart_accepted_eviction");
        let _cch_disk = SimulatedDisk::new_in_memory(&cch_dir).map_err(|e| anyhow::anyhow!(e))?;
        let cch_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;

        let udt_script = fnn::ckb::contracts::get_script_by_contract(
            fnn::ckb::contracts::Contract::SimpleUDT,
            &[31u8; 32],
        );
        let peer_idx = (1..self.runtime.peers.len())
            .find(|&b| self.runtime.link(0, b))
            .unwrap_or(1);
        let _udt_ch = self.open_udt_channel(0, peer_idx, 100_000, 0, udt_script.clone())?;
        self.step()?;

        let node0_actor = self.runtime.actor(0)?;
        let wrapped_btc_json: ckb_jsonrpc_types::Script = udt_script.clone().into();
        let sim_lnd = Arc::new(SimLndBackend::new(Currency::Fibd));
        let cch_config = CchConfig {
            wrapped_btc_type_script: Some(serde_json::to_string(&wrapped_btc_json)?),
            order_expiry_delta_seconds: 36 * 3600,
            ckb_final_tlc_expiry_delta_seconds: 60 * 3600,
            btc_final_tlc_expiry_delta_blocks: 360,
            min_outgoing_invoice_expiry_delta_seconds: 6 * 3600,
            ..Default::default()
        };

        let payee_key = Privkey::from([(peer_idx + 1) as u8; 32]);
        let make_fiber_invoice =
            |rng: &mut StdRng| -> Result<(Hash256, Hash256, fnn::invoice::CkbInvoice)> {
                let mut preimage_bytes = [0u8; 32];
                let mut secret_bytes = [0u8; 32];
                rng.fill(&mut preimage_bytes);
                rng.fill(&mut secret_bytes);
                let preimage = Hash256::from(preimage_bytes);
                let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
                let invoice = InvoiceBuilder::new(Currency::Fibd)
                    .amount(Some(10_000))
                    .udt_type_script(udt_script.clone())
                    .payment_hash(payment_hash)
                    .hash_algorithm(HashAlgorithm::Sha256)
                    .payment_secret(Hash256::from(secret_bytes))
                    .expiry_time(Duration::from_secs(72 * 3600))
                    .final_expiry_delta(6 * 3600 * 1000)
                    .payee_pub_key(payee_key.pubkey().into())
                    .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
                Ok((payment_hash, preimage, invoice))
            };

        // 1. Start first CchActor instance and create a mix of IncomingAccepted and Pending
        //    ReceiveBTC orders backed by persistent SQLite Store + SimLndBackend.
        let token1 = CancellationToken::new();
        let tracker1 = TaskTracker::new();
        let (cch_actor1, cch_handle1) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config.clone(),
                    tracker: tracker1.clone(),
                    token: token1.clone(),
                    network_actor: Some(node0_actor.clone()),
                    node_keypair: Some(fnn::fiber::KeyPair::try_from([1u8; 32].as_slice()).unwrap()),
                    store: cch_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        let mut accepted_orders: Vec<(Hash256, Hash256)> = Vec::with_capacity(num_accepted);
        let mut pending_hashes = Vec::with_capacity(num_pending);
        for idx in 0..(num_accepted + num_pending) {
            let is_accepted = idx < num_accepted;
            let (payment_hash, preimage, fiber_invoice) = make_fiber_invoice(&mut rng)?;
            if is_accepted {
                // Register as a hold invoice (no preimage) on peer_idx so the outgoing Fiber
                // payment stays in-flight and the CCH order remains non-final across restart.
                self.runtime
                    .store(peer_idx)?
                    .insert_invoice(fiber_invoice.clone(), None)?;
            }
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor1.send_message(CchMessage::ReceiveBTC(
                ReceiveBTC {
                    fiber_pay_req: fiber_invoice.to_string(),
                },
                tx.into(),
            ))?;
            let order = self.until("CCH restart: initial ReceiveBTC created", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => {
                        Ok(Some(res.map_err(|e| {
                            anyhow::anyhow!("initial ReceiveBTC #{idx}: {e}")
                        })?))
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("initial ReceiveBTC #{idx} closed: {e}")),
                }
            })?;
            ensure!(order.status == CchOrderStatus::Pending);

            if is_accepted {
                // Wait for LndTrackerActor to subscribe, then accept the hold invoice on SimLnd.
                self.until("CCH restart: initial LND invoice subscribed", |_| {
                    tick_rt(&rt, Duration::from_millis(10));
                    Ok(sim_lnd
                        .has_active_invoice_subscriber(&payment_hash)
                        .then_some(()))
                })?;
                sim_lnd.accept_invoice(payment_hash);
                self.until(
                    "CCH restart: order transitions to IncomingAccepted and hold TLC arrives",
                    |s| {
                        tick_rt(&rt, Duration::from_millis(10));
                        let persisted = cch_store
                            .get_cch_order(&payment_hash)
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let hold_received =
                            s.runtime.store(peer_idx)?.get_invoice_status(&payment_hash)
                                == Some(CkbInvoiceStatus::Received);
                        Ok((matches!(
                            persisted.status,
                            CchOrderStatus::IncomingAccepted | CchOrderStatus::OutgoingInFlight
                        ) && hold_received)
                            .then_some(()))
                    },
                )?;
                accepted_orders.push((payment_hash, preimage));
            } else {
                pending_hashes.push(payment_hash);
            }
        }

        // 2b. Persist a ReceiveBTC creation-intent (#8) whose LND hold invoice is ALREADY
        //     `Accepted` on SimLndBackend before restart, and create one additional Pending order
        //     that will be silently marked `Accepted` on LND without delivering its stream event
        //     (#3: delayed LND Accepted event under capacity pressure), while also testing #4
        //     (concurrent SendBTC on the same payment_hash rejected while ReceiveBTC is gated).
        let (delayed_accepted_hash, _delayed_preimage, delayed_fiber_inv) =
            make_fiber_invoice(&mut rng)?;
        {
            let gate = Arc::new(tokio::sync::Notify::new());
            let entered = Arc::new(tokio::sync::Notify::new());
            sim_lnd.set_add_hold_invoice_gate(Some(gate.clone()), Some(entered.clone()));

            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor1.send_message(CchMessage::ReceiveBTC(
                ReceiveBTC {
                    fiber_pay_req: delayed_fiber_inv.to_string(),
                },
                tx.into(),
            ))?;
            for _ in 0..8 {
                tick_rt(&rt, Duration::from_millis(10));
            }

            // #4: Concurrent SendBTC on the same payment_hash while ReceiveBTC is pending on LND
            // must be rejected with ConflictingSendBTCRequest.
            let conflict_btc_req = build_simulated_bolt11_invoice(
                Currency::Fibd,
                delayed_accepted_hash,
                10_000_000,
                24,
                72 * 3600,
                fnn::now_timestamp_as_millis_u64() / 1_000,
            );
            let (s_tx, mut s_rx) = tokio::sync::oneshot::channel();
            cch_actor1.send_message(CchMessage::SendBTC(
                SendBTC {
                    btc_pay_req: conflict_btc_req,
                    currency: Currency::Fibd,
                },
                s_tx.into(),
            ))?;
            let conflict_res = self.until("CCH #4: concurrent SendBTC rejected", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match s_rx.try_recv() {
                    Ok(res) => Ok(Some(res)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("CCH #4 reply closed: {e}")),
                }
            })?;
            ensure!(
                matches!(conflict_res, Err(CchError::ConflictingSendBTCRequest(h)) if h == delayed_accepted_hash),
                "CCH #4: expected ConflictingSendBTCRequest for {delayed_accepted_hash:x}, got {conflict_res:?}"
            );
            self.coverage.hit("cch_cross_direction_hash_reserved");

            sim_lnd.set_add_hold_invoice_gate(None, None);
            gate.notify_waiters();
            let order = self.until("CCH #3: delayed-accepted ReceiveBTC created", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(
                        res.map_err(|e| anyhow::anyhow!("delayed ReceiveBTC: {e}"))?,
                    )),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("delayed ReceiveBTC closed: {e}")),
                }
            })?;
            ensure!(order.status == CchOrderStatus::Pending);
        }

        let (intent_hash, intent_preimage, intent_fiber_inv) = make_fiber_invoice(&mut rng)?;
        // Register as a hold invoice (no preimage) on peer_idx so the recovered order's outgoing
        // Fiber payment stays in-flight instead of failing immediately and freeing its tracker slot.
        self.runtime
            .store(peer_idx)?
            .insert_invoice(intent_fiber_inv.clone(), None)?;
        sim_lnd.insert_accepted_invoice(intent_hash, 10_100_000, 360);
        cch_store
            .insert_receive_btc_order_creation(CchReceiveBtcOrderCreation {
                created_at: fnn::now_timestamp_as_millis_u64() / 1_000,
                order_expiry_delta_seconds: cch_config.order_expiry_delta_seconds,
                fiber_pay_req: intent_fiber_inv.to_string(),
                payment_hash: intent_hash,
                amount_sats: 10_000,
                fee_sats: 100,
                wrapped_btc_type_script: wrapped_btc_json.clone(),
                btc_final_tlc_expiry_delta_blocks: cch_config.btc_final_tlc_expiry_delta_blocks,
                max_outgoing_fee_percentage: cch_config.max_outgoing_fee_percentage,
            })
            .map_err(|e| anyhow::anyhow!("insert_receive_btc_order_creation: {e}"))?;

        // Also pre-seed:
        // (a) a durable `CchSendBtcOrderCreation` intent to exercise `resume_send_btc_order_creation`
        //     on restart, and
        // (b) an already-expired `CchReceiveBtcOrderCreation` intent (no LND invoice) to verify
        //     restart rejects it cleanly without creating a live order.
        let (send_intent_hash, _, send_intent_fiber_inv) = make_fiber_invoice(&mut rng)?;
        let send_intent_btc_req = build_simulated_bolt11_invoice(
            Currency::Fibd,
            send_intent_hash,
            10_000_000,
            24,
            72 * 3600,
            fnn::now_timestamp_as_millis_u64() / 1_000,
        );
        cch_store
            .insert_send_btc_order_creation(fnn::fiber_types::CchSendBtcOrderCreation {
                created_at: fnn::now_timestamp_as_millis_u64() / 1_000,
                order_expiry_delta_seconds: cch_config.order_expiry_delta_seconds,
                btc_pay_req: send_intent_btc_req,
                payment_hash: send_intent_hash,
                incoming_invoice: send_intent_fiber_inv,
                fee_sats: 100,
                wrapped_btc_type_script: wrapped_btc_json.clone(),
            })
            .map_err(|e| anyhow::anyhow!("insert_send_btc_order_creation: {e}"))?;

        let (expired_intent_hash, _, expired_intent_fiber_inv) = make_fiber_invoice(&mut rng)?;
        cch_store
            .insert_receive_btc_order_creation(CchReceiveBtcOrderCreation {
                created_at: 1,
                order_expiry_delta_seconds: 60,
                fiber_pay_req: expired_intent_fiber_inv.to_string(),
                payment_hash: expired_intent_hash,
                amount_sats: 10_000,
                fee_sats: 100,
                wrapped_btc_type_script: wrapped_btc_json.clone(),
                btc_final_tlc_expiry_delta_blocks: cch_config.btc_final_tlc_expiry_delta_blocks,
                max_outgoing_fee_percentage: cch_config.max_outgoing_fee_percentage,
            })
            .map_err(|e| anyhow::anyhow!("insert expired receive_btc_order_creation: {e}"))?;

        // 2. Shut down the first CchActor cleanly and reopen the same persistent Store.
        token1.cancel();
        cch_actor1.stop(None);
        for _ in 0..10 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        let _ = rt.block_on(cch_handle1);
        drop(cch_store);
        for &(hash, _) in &accepted_orders {
            ensure!(
                !sim_lnd.has_active_invoice_subscriber(&hash),
                "first CchActor LND subscriber for {hash:x} should be closed after shutdown"
            );
        }

        let reopened_store =
            open_store_with_migration(&cch_dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                .map_err(|e| anyhow::anyhow!(e))?;
        let token2 = CancellationToken::new();
        let tracker2 = TaskTracker::new();
        let (cch_actor2, cch_handle2) = rt.block_on(async {
            Actor::spawn(
                None,
                CchActor::<Store>::with_lnd_clients(sim_lnd.clone(), sim_lnd.clone()),
                CchArgs {
                    config: cch_config,
                    tracker: tracker2.clone(),
                    token: token2.clone(),
                    network_actor: Some(node0_actor),
                    node_keypair: Some(fnn::fiber::KeyPair::try_from([1u8; 32].as_slice()).unwrap()),
                    store: reopened_store.clone(),
                    currency: Currency::Fibd,
                },
            )
            .await
        })?;
        self.runtime
            .store_change_port(0)?
            .subscribe(cch_actor2.clone());

        // Wait for startup recovery (`recover_persisted_order` + receive/send creation-intent
        // recovery) to re-subscribe all restored orders on `SimLndBackend` and promote both
        // valid creation intents before leaving startup recovery.
        self.until(
            "CCH restart: all restored orders re-subscribed on LND",
            |_| {
                tick_rt(&rt, Duration::from_millis(10));
                let all_subscribed = accepted_orders
                    .iter()
                    .map(|(h, _)| h)
                    .chain(pending_hashes.iter())
                    .chain(std::iter::once(&delayed_accepted_hash))
                    .chain(std::iter::once(&intent_hash))
                    .all(|h| sim_lnd.has_active_invoice_subscriber(h));
                let intent_recovered = reopened_store.get_cch_order(&intent_hash).is_ok();
                let send_intent_recovered = reopened_store.get_cch_order(&send_intent_hash).is_ok();
                Ok((all_subscribed && intent_recovered && send_intent_recovered).then_some(()))
            },
        )?;
        // Let the final empty `ContinueStartupRecovery` tick finish clearing
        // `startup_recovery_in_progress`.
        for _ in 0..30 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        // Silently accept `delayed_accepted_hash` on LND (no stream event emitted yet, #3).
        sim_lnd.accept_invoice_silently(delayed_accepted_hash);
        for &(hash, _) in &accepted_orders {
            let persisted = reopened_store
                .get_cch_order(&hash)
                .map_err(|e| anyhow::anyhow!(e))?;
            ensure!(
                matches!(
                    persisted.status,
                    CchOrderStatus::IncomingAccepted | CchOrderStatus::OutgoingInFlight
                ),
                "restored order {hash:x} unexpectedly changed status before pressure: {:?}",
                persisted.status
            );
        }

        // Ensure the recovered `intent_hash` outgoing Fiber TLC handshake finishes on
        // `self.runtime` before teleporting virtual wall-clock time by `ttl_advance_mins`;
        // advancing >30s while `waiting_ack == true` legitimately triggers
        // `PEER_CHANNEL_RESPONSE_TIMEOUT` force-close on the active UDT channel.
        self.until(
            "CCH restart: recovered intent Fiber hold TLC committed and acked",
            |s| {
                tick_rt(&rt, Duration::from_millis(10));
                let received = s.runtime.store(peer_idx)?.get_invoice_status(&intent_hash)
                    == Some(CkbInvoiceStatus::Received);
                let peer_pubkey = s.runtime.peers[peer_idx];
                let acked = s
                    .runtime
                    .store(0)?
                    .get_channel_states(Some(peer_pubkey))
                    .into_iter()
                    .all(|(_, ch_id, state)| {
                        !matches!(state, fnn::fiber::ChannelState::ChannelReady)
                            || [0, peer_idx].iter().all(|&node| {
                                s.runtime.channel(node, &ch_id).is_none_or(|st| {
                                    !matches!(st.state, fnn::fiber::ChannelState::ChannelReady)
                                        || !st.tlc_state.waiting_ack
                                })
                            })
                    });
                Ok((received && acked).then_some(()))
            },
        )?;

        // 3. Advance virtual clock past UNPAID_TRACKER_RESERVATION_TTL_SECS (15 min) so only
        //    the restarted orders are older than the unpaid reservation TTL.
        self.advance_clock_by(ttl_advance_mins * 60 * 1_000);

        // 4. Fill remaining tracker slots up to MAX_TRACKED_INVOICES (100) with fresh unpaid
        //    ReceiveBTC orders (their `reserved_at` is current and therefore NOT stale).
        let fresh_fill = MAX_TRACKED_INVOICES - (num_accepted + num_pending + 2);
        for idx in 0..fresh_fill {
            let (_hash, _preimage, fiber_invoice) = make_fiber_invoice(&mut rng)?;
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor2.send_message(CchMessage::ReceiveBTC(
                ReceiveBTC {
                    fiber_pay_req: fiber_invoice.to_string(),
                },
                tx.into(),
            ))?;
            let order = self.until("CCH restart: fresh ReceiveBTC fills capacity", |_| {
                tick_rt(&rt, Duration::from_millis(5));
                match rx.try_recv() {
                    Ok(res) => {
                        Ok(Some(res.map_err(|e| {
                            anyhow::anyhow!("fresh ReceiveBTC #{idx}: {e}")
                        })?))
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("fresh ReceiveBTC #{idx} closed: {e}")),
                }
            })?;
            ensure!(order.status == CchOrderStatus::Pending);
        }

        // 5a. While `pending_hashes` are still `Open` on LND, capacity pressure MUST NOT blindly
        //     evict any open or accepted invoice (reconciliation via `lookup_invoice_v2` skips Open
        //     and Accepted invoices).
        {
            let (_hash, _preimage, fiber_invoice) = make_fiber_invoice(&mut rng)?;
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor2.send_message(CchMessage::ReceiveBTC(
                ReceiveBTC {
                    fiber_pay_req: fiber_invoice.to_string(),
                },
                tx.into(),
            ))?;
            let open_pressure = self.until("CCH #3: Open invoices not blindly evicted", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(res)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("open pressure ReceiveBTC closed: {e}")),
                }
            })?;
            ensure!(
                matches!(
                    open_pressure,
                    Err(CchError::LndInvoiceTrackerCapacityExceeded(_))
                ),
                "CCH #3: stale Open/Accepted LND invoices must not be blindly evicted; got {open_pressure:?}"
            );
        }

        // 5b. Silently mark `pending_hashes` as `Canceled` on LND (simulating missed cancel stream
        //     events). Now capacity pressure reconciles with LND via `lookup_invoice_v2`:
        //     - `num_pending` canceled orders are reclaimed and new orders succeed.
        //     - The `(num_pending + 1)`-th order MUST NOT evict `accepted_orders`,
        //       `delayed_accepted_hash` (#3), or `intent_hash` (#8), and must fail with
        //       `LndInvoiceTrackerCapacityExceeded`.
        for &hash in &pending_hashes {
            sim_lnd.cancel_invoice_silently(hash);
        }
        let mut pressure_results = Vec::with_capacity(num_pending + 1);
        for idx in 0..=num_pending {
            let (_hash, _preimage, fiber_invoice) = make_fiber_invoice(&mut rng)?;
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            cch_actor2.send_message(CchMessage::ReceiveBTC(
                ReceiveBTC {
                    fiber_pay_req: fiber_invoice.to_string(),
                },
                tx.into(),
            ))?;
            let outcome = self.until("CCH restart: pressure ReceiveBTC reply", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match rx.try_recv() {
                    Ok(res) => Ok(Some(res)),
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => Ok(None),
                    Err(e) => Err(anyhow::anyhow!("pressure ReceiveBTC #{idx} closed: {e}")),
                }
            })?;
            pressure_results.push(outcome);
        }
        // Tick runtime so any cancellation tokens or eviction events propagate to CchActor & SimLnd.
        for _ in 0..15 {
            tick_rt(&rt, Duration::from_millis(10));
        }

        // 6. Universal CCH Invariant assertions:
        //    - Every restarted `IncomingAccepted` order, the delayed-event `Accepted` order (#3),
        //      and the recovered creation-intent `Accepted` order (#8) must remain active and NOT
        //      evicted or cancelled under capacity pressure.
        //    - The overflow pressure request beyond `num_pending` must fail with capacity exceeded.
        for &(hash, _) in &accepted_orders {
            let order = reopened_store
                .get_cch_order(&hash)
                .map_err(|e| anyhow::anyhow!(e))?;
            ensure!(
                matches!(
                    order.status,
                    CchOrderStatus::IncomingAccepted | CchOrderStatus::OutgoingInFlight
                ),
                "PR #1798 Issue #5: restarted IncomingAccepted ReceiveBTC order {hash:x} was evicted under capacity pressure (status={:?}, failure_reason={:?})",
                order.status,
                order.failure_reason
            );
            ensure!(
                sim_lnd.has_active_invoice_subscriber(&hash) && !sim_lnd.was_cancelled(&hash),
                "PR #1798 Issue #5: restarted IncomingAccepted ReceiveBTC order {hash:x} lost its active LND invoice subscription or was cancelled under capacity pressure"
            );
        }
        ensure!(
            sim_lnd.has_active_invoice_subscriber(&delayed_accepted_hash)
                && !sim_lnd.was_cancelled(&delayed_accepted_hash),
            "CCH #3: LND Accepted invoice with delayed event {delayed_accepted_hash:x} was evicted/cancelled under capacity pressure"
        );
        self.coverage.hit("cch_delayed_accepted_protected");
        ensure!(
            sim_lnd.has_active_invoice_subscriber(&intent_hash)
                && !sim_lnd.was_cancelled(&intent_hash),
            "CCH #8: creation-intent recovered Accepted invoice {intent_hash:x} was evicted/cancelled under capacity pressure"
        );
        self.coverage.hit("cch_creation_intent_accepted_protected");
        let resumed_send_order = reopened_store
            .get_cch_order(&send_intent_hash)
            .map_err(|e| anyhow::anyhow!("resumed CchSendBtcOrderCreation missing order: {e}"))?;
        ensure!(
            resumed_send_order.status == CchOrderStatus::Pending
                && reopened_store
                    .get_send_btc_order_creation(&send_intent_hash)
                    .is_err(),
            "CchSendBtcOrderCreation was not cleanly promoted on restart: status={:?}",
            resumed_send_order.status
        );
        self.coverage.hit("cch_send_btc_creation_intent_resumed");
        ensure!(
            reopened_store.get_cch_order(&expired_intent_hash).is_err()
                && reopened_store
                    .get_receive_btc_order_creation(&expired_intent_hash)
                    .is_ok(),
            "expired CchReceiveBtcOrderCreation should be rejected without creating a live order"
        );
        self.coverage.hit("cch_expired_receive_intent_rejected");
        ensure!(
            pressure_results
                .iter()
                .take(num_pending)
                .all(|res| res.is_ok()),
            "CCH #3: LND-canceled stale invoices should be reclaimed under capacity pressure; got {:?}",
            &pressure_results[..num_pending]
        );
        ensure!(
            matches!(
                pressure_results.last(),
                Some(Err(CchError::LndInvoiceTrackerCapacityExceeded(_)))
            ),
            "PR #1798 Issue #5: overflow ReceiveBTC beyond LND-canceled slots should fail with LndInvoiceTrackerCapacityExceeded instead of evicting Accepted orders; got {:?}",
            pressure_results.last()
        );

        // 7. Settle each restored Fiber hold invoice on `peer_idx` (including the creation-intent
        //    recovered order) -> `cch_actor2` settles the incoming LND hold invoice on
        //    `SimLndBackend` -> `SimLndBackend` broadcasts `Settled` on the STILL-ACTIVE LND
        //    subscription -> `cch_actor2` advances the order to `Success`!
        accepted_orders.push((intent_hash, intent_preimage));
        for &(hash, preimage) in &accepted_orders {
            let mut settle_reply = self.runtime.request(peer_idx, |reply| {
                FiberActorCommand::SettleInvoice(hash, preimage, reply)
            })?;
            self.until("CCH restart: settle Fiber hold invoice", |_| {
                tick_rt(&rt, Duration::from_millis(10));
                match receive(&mut settle_reply)? {
                    Some(res) => res
                        .map(Some)
                        .map_err(|e| anyhow::anyhow!("SettleInvoice({hash:x}): {e:?}")),
                    None => Ok(None),
                }
            })?;
            let settled_order = self.until(
                "CCH restart: subsequent LND Settled event advances restored order to Success",
                |_| {
                    tick_rt(&rt, Duration::from_millis(20));
                    let order = reopened_store
                        .get_cch_order(&hash)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    Ok((order.status == CchOrderStatus::Success).then_some(order))
                },
            )?;
            ensure!(
                settled_order.payment_preimage == Some(preimage)
                    && sim_lnd.settled_preimage(&hash) == Some(preimage),
                "PR #1798 Issue #5: restored order {hash:x} did not settle LND with exact preimage"
            );
        }
        self.wait_payment_actor(0)?;
        crate::oracle::audit_cch_orders(
            &reopened_store,
            self.runtime.store(0).ok().as_ref(),
            "cch-restart-accepted-eviction",
        )?;

        token2.cancel();
        cch_actor2.stop(None);
        for _ in 0..5 {
            tick_rt(&rt, Duration::from_millis(10));
        }
        let _ = rt.block_on(cch_handle2);
        if !is_swarm_probe {
            self.runtime.note(format_args!(
                "PR #1798 Issue #5 verified: restarted IncomingAccepted ReceiveBTC order(s) survived capacity pressure and settled cleanly via active LND subscription"
            ));
        }
        Ok(())
    }
}
