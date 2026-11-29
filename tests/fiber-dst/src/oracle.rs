//! Strict simulation oracles and deterministic coverage accounting for `fiber-dst`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::{bail, ensure, Context as _, Result};
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::PaymentSessionExt;
use fnn::fiber::{ChannelState, Hash256, PaymentStatus};
use fnn::fiber_types::{CloseFlags, NodeId, TlcErrorCode};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore};
use fnn::lsp::{LspPaymentDeliveryStatus, LspPaymentDeliveryStore, TenantId};
use fnn::simulation;
use fnn::store::NodeNamespace;
use fnn::watchtower::WatchtowerStore;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

use crate::harness::Harness;
use crate::host::NAMES;

/// Patterns of `ERROR`-level logs emitted by production Fiber actors that indicate a real
/// protocol or state-machine defect rather than an expected injected transport/disk fault.
const FORBIDDEN_ERROR_PATTERNS: &[(&str, &str)] = &[
    (
        "Unable to build and sign funding tx in state AwaitingChannelReady",
        "non-idempotent TxSignatures replay rejected as InvalidState",
    ),
    (
        "lock poisoned",
        "unexpected poisoned mutex in production store or registry",
    ),
];

/// Collected `ERROR` event captured during a single deterministic simulation run.
#[derive(Clone, Debug)]
pub(crate) struct CapturedError {
    pub(crate) target: String,
    pub(crate) message: String,
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{value:?}");
        } else if self.message.is_empty() {
            self.message = format!("{}={value:?}", field.name());
        } else {
            self.message
                .push_str(&format!(" {}={value:?}", field.name()));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_owned();
        } else if self.message.is_empty() {
            self.message = format!("{}={value}", field.name());
        } else {
            self.message.push_str(&format!(" {}={value}", field.name()));
        }
    }
}

/// Shared handle collecting all `tracing::Level::ERROR` events emitted on the simulation thread.
#[derive(Clone, Default)]
pub(crate) struct ErrorOracle {
    errors: Arc<Mutex<Vec<CapturedError>>>,
}

impl ErrorOracle {
    pub(crate) fn layer(&self) -> ErrorOracleLayer {
        ErrorOracleLayer {
            errors: self.errors.clone(),
        }
    }

    /// Check captured `ERROR` events against forbidden protocol-violation patterns.
    /// Any `Actor unexpectedly panicked` fails unless an injected SQLite disk fault actually
    /// fired during the run AND the panic message reflects an injected SQLite I/O or disk-full error.
    pub(crate) fn check(&self, disk_fault_actually_hit: bool) -> Result<()> {
        let errors = self.errors.lock().expect("error oracle lock");
        for entry in errors.iter() {
            for &(pattern, reason) in FORBIDDEN_ERROR_PATTERNS {
                if entry.message.contains(pattern) {
                    bail!(
                        "ErrorOracle caught forbidden error ({reason}): [{}] {}",
                        entry.target,
                        entry.message
                    );
                }
            }
            if entry.message.contains("Actor unexpectedly panicked") {
                let is_injected_disk_error = entry.message.contains("disk I/O error")
                    || entry.message.contains("database or disk is full")
                    || entry.message.contains("database is locked")
                    || entry.message.contains("database table is locked")
                    || entry.message.contains("SQLITE_IOERR")
                    || entry.message.contains("SQLITE_FULL")
                    || entry.message.contains("SQLITE_BUSY")
                    || entry.message.contains("SQLITE_LOCKED");
                if !(disk_fault_actually_hit && is_injected_disk_error) {
                    bail!(
                        "ErrorOracle caught unexpected actor panic (disk_fault_hit={disk_fault_actually_hit}): [{}] {}",
                        entry.target,
                        entry.message
                    );
                }
            }
        }
        Ok(())
    }

    /// Snapshot all captured error messages for diagnostics or targeted assertions.
    #[allow(dead_code)]
    pub(crate) fn snapshot(&self) -> Vec<CapturedError> {
        self.errors.lock().expect("error oracle lock").clone()
    }
}

pub(crate) struct ErrorOracleLayer {
    errors: Arc<Mutex<Vec<CapturedError>>>,
}

impl<S: Subscriber> Layer<S> for ErrorOracleLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if *event.metadata().level() != Level::ERROR {
            return;
        }
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        self.errors
            .lock()
            .expect("error oracle lock")
            .push(CapturedError {
                target: event.metadata().target().to_owned(),
                message: visitor.message,
            });
    }
}

/// Install a scoped thread-local subscriber carrying `ErrorOracleLayer` (plus an optional
/// `RUST_LOG` stderr fmt layer when `RUST_LOG` is set) for the duration of `f`.
pub(crate) fn with_error_oracle<T>(f: impl FnOnce(ErrorOracle) -> T) -> T {
    let oracle = ErrorOracle::default();
    let layer = oracle.layer();
    if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
        let subscriber = tracing_subscriber::registry().with(layer).with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(filter),
        );
        tracing::subscriber::with_default(subscriber, || f(oracle))
    } else {
        let subscriber = tracing_subscriber::registry().with(layer);
        tracing::subscriber::with_default(subscriber, || f(oracle))
    }
}

/// Armed-vs-fired telemetry for one injectable fault or pause class.
#[derive(Clone, Debug, serde::Serialize)]
pub struct FaultTelemetry {
    /// Stable fault class identifier (e.g. `chaos:crash`, `pause:ForwardFulfill`).
    pub name: String,
    /// Number of times this fault class was armed during the run.
    pub armed: u64,
    /// Number of times this fault class actually fired/took effect.
    pub fired: u64,
}

/// Machine-readable report emitted by `--report-json` for mechanical telemetry and determinism gates.
#[derive(Clone, Debug, serde::Serialize)]
pub struct RunReport {
    /// Human-readable scenario name.
    pub scenario: String,
    /// Seed controlling this simulation run.
    pub seed: u64,
    /// Deterministic CKB-blake2b digest of the complete logical trace.
    pub trace_digest: String,
    /// Deterministic CKB-blake2b digest of persisted node, watchtower, and SDK wallet state.
    pub state_digest: String,
    /// Armed-vs-fired counters for every fault class touched during the run.
    pub faults: Vec<FaultTelemetry>,
    /// General protocol/scenario branch hit counters.
    pub coverage: BTreeMap<String, u64>,
    /// Negative (`never!`) invariant violation counters (all entries must remain `0`).
    pub never_gates: BTreeMap<String, u64>,
}

impl RunReport {
    /// Enforce honesty telemetry: zero vacuous faults (`armed > 0 && fired == 0`)
    /// and zero `never!` negative gate violations.
    pub fn assert_coverage(&self) -> Result<()> {
        let vacuous: Vec<String> = self
            .faults
            .iter()
            .filter(|f| f.armed > 0 && f.fired == 0)
            .map(|f| format!("{}(armed={}, fired=0)", f.name, f.armed))
            .collect();
        let never_hits: Vec<String> = self
            .never_gates
            .iter()
            .filter(|(_, &count)| count > 0)
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        if !vacuous.is_empty() || !never_hits.is_empty() {
            bail!(
                "honesty telemetry gate failed: vacuous_faults=[{}] never_violations=[{}]",
                vacuous.join(", "),
                never_hits.join(", ")
            );
        }
        Ok(())
    }
}

/// Complete output of one simulation run, pairing its replay trace with structured telemetry.
#[derive(Clone, Debug)]
pub struct RunOutput {
    /// Logical trace lines emitted by the driver and hosts.
    pub trace: Vec<String>,
    /// Structured telemetry and deterministic state digests for mechanical verification.
    pub report: RunReport,
}

/// Deterministic fault and protocol-branch coverage counters accumulated across one DST run.
#[derive(Clone, Default)]
pub(crate) struct CoverageTracker {
    hits: Rc<RefCell<BTreeMap<String, u64>>>,
    armed: Rc<RefCell<BTreeMap<String, u64>>>,
    fired: Rc<RefCell<BTreeMap<String, u64>>>,
    never_gates: Rc<RefCell<BTreeMap<String, u64>>>,
}

impl CoverageTracker {
    pub(crate) fn hit(&self, key: &'static str) {
        *self.hits.borrow_mut().entry(key.to_string()).or_insert(0) += 1;
    }

    pub(crate) fn add(&self, key: &'static str, delta: u64) {
        if delta > 0 {
            *self.hits.borrow_mut().entry(key.to_string()).or_insert(0) += delta;
        }
    }

    pub(crate) fn arm(&self, key: impl Into<String>) {
        let key = key.into();
        *self.armed.borrow_mut().entry(key.clone()).or_insert(0) += 1;
        self.fired.borrow_mut().entry(key).or_insert(0);
    }

    pub(crate) fn record_fired(&self, key: impl Into<String>, delta: u64) {
        let key = key.into();
        self.armed.borrow_mut().entry(key.clone()).or_insert(0);
        *self.fired.borrow_mut().entry(key).or_insert(0) += delta;
    }

    #[allow(dead_code)]
    pub(crate) fn register_never_gate(&self, key: impl Into<String>) {
        self.never_gates.borrow_mut().entry(key.into()).or_insert(0);
    }

    #[allow(dead_code)]
    pub(crate) fn record_never_violation(&self, key: impl Into<String>) {
        *self.never_gates.borrow_mut().entry(key.into()).or_insert(0) += 1;
    }

    pub(crate) fn fault_entries(&self) -> Vec<FaultTelemetry> {
        let armed = self.armed.borrow();
        let fired = self.fired.borrow();
        let mut keys = BTreeSet::new();
        keys.extend(armed.keys().cloned());
        keys.extend(fired.keys().cloned());
        keys.into_iter()
            .map(|name| FaultTelemetry {
                armed: armed.get(&name).copied().unwrap_or(0),
                fired: fired.get(&name).copied().unwrap_or(0),
                name,
            })
            .collect()
    }

    pub(crate) fn snapshot_hits(&self) -> BTreeMap<String, u64> {
        self.hits.borrow().clone()
    }

    pub(crate) fn snapshot_never_gates(&self) -> BTreeMap<String, u64> {
        self.never_gates.borrow().clone()
    }

    pub(crate) fn format_summary(&self) -> String {
        let hits = self.hits.borrow();
        hits.iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(" ")
    }
}

pub(crate) fn digest_lines(lines: &[String]) -> String {
    let mut joined = Vec::new();
    for line in lines {
        joined.extend_from_slice(line.as_bytes());
        joined.push(b'\n');
    }
    let hash = fnn::fiber::HashAlgorithm::CkbHash.hash(&joined);
    hex::encode(hash)
}

/// Compute a deterministic digest over persisted node channel states, payment sessions,
/// invoice statuses, watchtower records, and SDK wallet snapshots.
pub(crate) fn compute_state_digest(harness: &Harness) -> String {
    let mut summary = String::new();
    for node in 0..harness.peers.len() {
        summary.push_str(&format!("node:{node}\n"));
        if let Ok(store) = harness.store(node) {
            let mut channels = store.get_all_channel_states();
            channels.sort_by_key(|c| c.id);
            for ch in channels {
                summary.push_str(&format!(
                    "  ch:{:?} st:{:?} l:{} r:{} cn:{:?} tlcs:{}/{} next:{}/{}\n",
                    ch.id,
                    ch.state,
                    ch.get_local_balance(),
                    ch.get_remote_balance(),
                    ch.get_current_commitment_numbers(),
                    ch.tlc_state.offered_tlcs.tlcs.len(),
                    ch.tlc_state.received_tlcs.tlcs.len(),
                    ch.tlc_state.offered_tlcs.next_tlc_id,
                    ch.tlc_state.received_tlcs.next_tlc_id,
                ));
            }
            let mut sessions = store.get_all_payment_sessions();
            sessions.sort_by_key(|s| s.payment_hash());
            for sess in sessions {
                summary.push_str(&format!(
                    "  pay:{:?} st:{:?} pre:{}\n",
                    sess.payment_hash(),
                    sess.status,
                    sess.payment_preimage().is_some(),
                ));
            }
            let mut watched = store.get_watch_channels();
            watched.sort_by_key(|a| a.channel_id);
            for w in watched {
                summary.push_str(&format!(
                    "  wt:{:?} rev:{:?} pend:{}/{}\n",
                    w.channel_id,
                    w.revocation_data.as_ref().map(|r| r.commitment_number),
                    w.pending_remote_settlement_data.local_amount,
                    w.pending_remote_settlement_data.remote_amount,
                ));
            }
            for tenant_ns in store.hosted_tenant_namespaces() {
                summary.push_str(&format!("  tenant_ns:{tenant_ns:?}\n"));
                let tstore = store.namespaced(tenant_ns);
                let mut tchannels = tstore.get_all_channel_states();
                tchannels.sort_by_key(|c| c.id);
                for ch in tchannels {
                    summary.push_str(&format!(
                        "    tch:{:?} st:{:?} l:{} r:{} cn:{:?}\n",
                        ch.id,
                        ch.state,
                        ch.get_local_balance(),
                        ch.get_remote_balance(),
                        ch.get_current_commitment_numbers(),
                    ));
                }
                let mut tsessions = tstore.get_all_payment_sessions();
                tsessions.sort_by_key(|s| s.payment_hash());
                for sess in tsessions {
                    summary.push_str(&format!(
                        "    tpay:{:?} st:{:?}\n",
                        sess.payment_hash(),
                        sess.status,
                    ));
                }
            }
        }
    }
    for (idx, wallet) in harness.wallets.borrow().iter().enumerate() {
        summary.push_str(&format!(
            "wallet:{idx} online:{} gen:{} refreshes:{} closing_sigs:{} rejections:{}\n",
            wallet.online,
            wallet.generation,
            wallet.token_refreshes,
            wallet.closing_sigs_applied,
            wallet.sdk_rejections_verified,
        ));
    }
    let hash = fnn::fiber::HashAlgorithm::CkbHash.hash(summary.as_bytes());
    hex::encode(hash)
}

/// Identifies either a public simulated Fiber node or a hosted LSP tenant endpoint.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Endpoint {
    Public(usize),
    Tenant(TenantId),
}

#[allow(dead_code)]
fn endpoint_store(harness: &Harness, endpoint: &Endpoint) -> Result<fnn::store::Store> {
    match endpoint {
        Endpoint::Public(node) => harness.store(*node),
        Endpoint::Tenant(tenant_id) => {
            let lsp_node = harness
                .lsp_node
                .context("Endpoint::Tenant requires a configured LSP node")?;
            let store = harness.store(lsp_node)?;
            Ok(store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str())))
        }
    }
}

#[allow(dead_code)]
fn endpoint_channel_state(
    harness: &Harness,
    endpoint: &Endpoint,
    channel_id: &Hash256,
) -> Result<Option<ChannelActorState>> {
    match endpoint {
        Endpoint::Public(node) => Ok(harness.channel(*node, channel_id).map(|rc| (*rc).clone())),
        Endpoint::Tenant(_) => {
            let store = endpoint_store(harness, endpoint)?;
            Ok(store.get_channel_actor_state(channel_id))
        }
    }
}

#[allow(dead_code)]
fn endpoint_payment_status(
    harness: &Harness,
    endpoint: &Endpoint,
    payment_hash: Hash256,
) -> Result<Option<PaymentStatus>> {
    match endpoint {
        Endpoint::Public(node) => Ok(harness.payment_status(*node, payment_hash)),
        Endpoint::Tenant(_) => {
            let store = endpoint_store(harness, endpoint)?;
            Ok(store
                .get_payment_session(payment_hash)
                .map(|session| session.effective_status(&store)))
        }
    }
}

#[allow(dead_code)]
fn endpoint_invoice_status(
    harness: &Harness,
    endpoint: &Endpoint,
    payment_hash: Hash256,
) -> Result<Option<CkbInvoiceStatus>> {
    let store = endpoint_store(harness, endpoint)?;
    Ok(store.get_invoice_status(&payment_hash))
}

#[allow(dead_code)]
fn check_channel_liveness(
    harness: &Harness,
    scope_label: &str,
    state: &ChannelActorState,
) -> Result<()> {
    let channel_id = state.get_id();
    ensure!(
        !state.signing_context.is_awaiting_signature(),
        "LivenessOracle: {scope_label} channel {channel_id} stuck in AwaitingSignature"
    );
    ensure!(
        !matches!(state.state, ChannelState::ShuttingDown(_)),
        "LivenessOracle: {scope_label} channel {channel_id} stuck in ShuttingDown({:?})",
        state.state
    );
    ensure!(
        !state.reestablishing,
        "LivenessOracle: {scope_label} channel {channel_id} stuck in reestablishing"
    );
    ensure!(
        state.is_closed() || !state.any_tlc_pending(),
        "LivenessOracle: {scope_label} open channel {channel_id} still has pending TLCs"
    );
    ensure!(
        state.is_closed() || !state.tlc_state.waiting_ack,
        "LivenessOracle: {scope_label} channel {channel_id} stuck waiting_ack"
    );
    ensure!(
        !state.is_waiting_onchain_settlement(),
        "LivenessOracle: {scope_label} channel {channel_id} stuck waiting_onchain_settlement"
    );
    if state.is_closed() {
        let funding_aborted = matches!(
            state.state,
            ChannelState::Closed(flags) if flags.contains(CloseFlags::FUNDING_ABORTED)
        );
        if !funding_aborted {
            ensure!(
                state.shutdown_transaction_hash.is_some(),
                "LivenessOracle: {scope_label} closed channel {channel_id} ({:?}) missing shutdown_transaction_hash",
                state.state
            );
        }
        if let Some(tx_hash) = state.shutdown_transaction_hash.clone() {
            let tx_hash = Hash256::from(tx_hash);
            if matches!(
                state.state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        || flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
            ) {
                ensure!(
                    harness.chain.commitment_settled(tx_hash),
                    "LivenessOracle: {scope_label} uncooperatively closed channel {channel_id} commitment {tx_hash} not settled on chain"
                );
            } else if let Some(funding_outpoint) = state.get_funding_transaction_outpoint() {
                let funding_tx: Hash256 = funding_outpoint.tx_hash().into();
                ensure!(
                    harness.chain.funding_spend(funding_tx) == Some(tx_hash),
                    "LivenessOracle: {scope_label} cooperatively closed channel {channel_id} tx {tx_hash} not confirmed on chain"
                );
            }
        }
    }
    Ok(())
}

/// Liveness / Escape-Hatch Oracle asserting bounded convergence with zero stuck channels,
/// payments, or hosted LSP deliveries.
#[allow(dead_code)]
pub(crate) struct LivenessOracle;

#[allow(dead_code)]
impl LivenessOracle {
    pub(crate) fn assert_converged(
        harness: &Harness,
        tracked_payments: &[(Endpoint, Hash256)],
        tracked_deliveries: &[Hash256],
    ) -> Result<()> {
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            for state in store.get_all_channel_states() {
                check_channel_liveness(harness, &label, &state)?;
            }
        }

        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    for state in tenant_store.get_all_channel_states() {
                        check_channel_liveness(harness, &label, &state)?;
                    }
                }
                if !tracked_deliveries.is_empty() {
                    let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                    for &payment_hash in tracked_deliveries {
                        let deliveries = lsp_store
                            .list_lsp_payment_deliveries_by_payment_hash(&payment_hash)
                            .map_err(|err| {
                                anyhow::anyhow!(
                                    "LivenessOracle: list deliveries for {payment_hash}: {err}"
                                )
                            })?;
                        ensure!(
                            !deliveries.is_empty(),
                            "LivenessOracle: tracked LSP delivery {payment_hash} missing from store"
                        );
                        for delivery in deliveries {
                            ensure!(
                                delivery.status.is_final(),
                                "LivenessOracle: LSP delivery {payment_hash} stuck in non-final status {:?}",
                                delivery.status
                            );
                        }
                    }
                }
            }
        }

        for (endpoint, payment_hash) in tracked_payments {
            let status = endpoint_payment_status(harness, endpoint, *payment_hash)?;
            ensure!(
                status.is_some_and(|st| st.is_final()),
                "LivenessOracle: payment {payment_hash} on {endpoint:?} not final: {status:?}"
            );
        }

        Ok(())
    }
}

/// Deterministic resource & DoS-bound snapshot collected from `Harness`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResourceSnapshot {
    pub(crate) sim_steps: u64,
    pub(crate) open_channels: BTreeMap<usize, usize>,
    pub(crate) pending_channels: BTreeMap<usize, usize>,
    pub(crate) actor_children: BTreeMap<usize, usize>,
    pub(crate) store_rows: BTreeMap<usize, u64>,
    pub(crate) store_bytes: BTreeMap<usize, u64>,
    pub(crate) sqlite_write_ops: BTreeMap<usize, u64>,
    pub(crate) sqlite_batch_commits: BTreeMap<usize, u64>,
    pub(crate) lsp_pending_deliveries: usize,
    pub(crate) lsp_registered_tenants: usize,
    pub(crate) lsp_active_tenants: usize,
}

/// Upper bounds checked between a baseline (`before`) and post-attack (`after`) `ResourceSnapshot`.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct ResourceLimits {
    pub(crate) max_steps: Option<u64>,
    pub(crate) max_open_channels: Option<usize>,
    pub(crate) max_pending_channels: Option<usize>,
    pub(crate) max_actor_children: Option<usize>,
    pub(crate) max_store_row_growth: Option<u64>,
    pub(crate) max_store_byte_growth: Option<u64>,
    pub(crate) max_sqlite_write_ops: Option<u64>,
    pub(crate) max_sqlite_batch_commits: Option<u64>,
    pub(crate) max_lsp_pending_deliveries: Option<usize>,
    pub(crate) max_lsp_registered_tenants: Option<usize>,
    pub(crate) max_lsp_active_tenants: Option<usize>,
}

#[allow(dead_code)]
impl ResourceLimits {
    pub(crate) fn check(&self, before: &ResourceSnapshot, after: &ResourceSnapshot) -> Result<()> {
        if let Some(limit) = self.max_steps {
            let delta = after.sim_steps.saturating_sub(before.sim_steps);
            ensure!(
                delta <= limit,
                "ResourceOracle: sim step delta {delta} exceeded max_steps {limit}"
            );
        }
        if let Some(limit) = self.max_open_channels {
            for (&node, &count) in &after.open_channels {
                ensure!(
                    count <= limit,
                    "ResourceOracle: node {} open_channels={count} exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_pending_channels {
            for (&node, &count) in &after.pending_channels {
                ensure!(
                    count <= limit,
                    "ResourceOracle: node {} pending_channels={count} exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_actor_children {
            for (&node, &count) in &after.actor_children {
                ensure!(
                    count <= limit,
                    "ResourceOracle: node {} actor_children={count} exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_store_row_growth {
            for (&node, &after_rows) in &after.store_rows {
                let before_rows = before.store_rows.get(&node).copied().unwrap_or(0);
                let growth = after_rows.saturating_sub(before_rows);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} store_row_growth={growth} ({before_rows} -> {after_rows}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_store_byte_growth {
            for (&node, &after_bytes) in &after.store_bytes {
                let before_bytes = before.store_bytes.get(&node).copied().unwrap_or(0);
                let growth = after_bytes.saturating_sub(before_bytes);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} store_byte_growth={growth} ({before_bytes} -> {after_bytes}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_sqlite_write_ops {
            for (&node, &after_ops) in &after.sqlite_write_ops {
                let before_ops = before.sqlite_write_ops.get(&node).copied().unwrap_or(0);
                let growth = after_ops.saturating_sub(before_ops);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} sqlite_write_ops_growth={growth} ({before_ops} -> {after_ops}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_sqlite_batch_commits {
            for (&node, &after_commits) in &after.sqlite_batch_commits {
                let before_commits = before.sqlite_batch_commits.get(&node).copied().unwrap_or(0);
                let growth = after_commits.saturating_sub(before_commits);
                ensure!(
                    growth <= limit,
                    "ResourceOracle: node {} sqlite_batch_commits_growth={growth} ({before_commits} -> {after_commits}) exceeded limit {limit}",
                    NAMES[node]
                );
            }
        }
        if let Some(limit) = self.max_lsp_pending_deliveries {
            ensure!(
                after.lsp_pending_deliveries <= limit,
                "ResourceOracle: lsp_pending_deliveries={} exceeded limit {limit}",
                after.lsp_pending_deliveries
            );
        }
        if let Some(limit) = self.max_lsp_registered_tenants {
            ensure!(
                after.lsp_registered_tenants <= limit,
                "ResourceOracle: lsp_registered_tenants={} exceeded limit {limit}",
                after.lsp_registered_tenants
            );
        }
        if let Some(limit) = self.max_lsp_active_tenants {
            ensure!(
                after.lsp_active_tenants <= limit,
                "ResourceOracle: lsp_active_tenants={} exceeded limit {limit}",
                after.lsp_active_tenants
            );
        }
        Ok(())
    }
}

/// Cross-Endpoint Consistency Oracle auditing payment/invoice bijection, closed-channel on-chain
/// symmetry, zero stranded on-chain settlements, and SQLite index/cache integrity.
#[allow(dead_code)]
pub(crate) struct ConsistencyOracle;

#[allow(dead_code)]
impl ConsistencyOracle {
    pub(crate) fn audit(
        harness: &Harness,
        payments: &[(Endpoint, Endpoint, Hash256)],
        closed_channels: &[(Endpoint, Endpoint, Hash256)],
    ) -> Result<()> {
        // 1. PaymentStatus::Success <-> CkbInvoiceStatus::Paid bijection.
        for (payer, payee, payment_hash) in payments {
            let pay_status = endpoint_payment_status(harness, payer, *payment_hash)?;
            let inv_status = endpoint_invoice_status(harness, payee, *payment_hash)?;
            let succeeded = pay_status == Some(PaymentStatus::Success);
            let paid = inv_status == Some(CkbInvoiceStatus::Paid);
            ensure!(
                succeeded == paid,
                "ConsistencyOracle: payment/invoice mismatch for {payment_hash}: payer={payer:?} ({pay_status:?}) vs payee={payee:?} ({inv_status:?})"
            );
            if succeeded
                && (matches!(payer, Endpoint::Tenant(_)) || matches!(payee, Endpoint::Tenant(_)))
            {
                if let Some(lsp_node) = harness.lsp_node {
                    if harness.node_available(lsp_node) {
                        let lsp_store = harness
                            .store(lsp_node)?
                            .namespaced(NodeNamespace::lsp_metadata());
                        let deliveries = lsp_store
                            .list_lsp_payment_deliveries_by_payment_hash(payment_hash)
                            .map_err(|err| {
                                anyhow::anyhow!(
                                    "ConsistencyOracle: list LSP deliveries for {payment_hash}: {err}"
                                )
                            })?;
                        if matches!(payer, Endpoint::Public(_))
                            && matches!(payee, Endpoint::Tenant(_))
                        {
                            ensure!(
                                !deliveries.is_empty(),
                                "ConsistencyOracle: succeeded public->tenant payment {payment_hash} missing LSP delivery row"
                            );
                        }
                        if !deliveries.is_empty() {
                            ensure!(
                                deliveries
                                    .iter()
                                    .any(|d| matches!(d.status, LspPaymentDeliveryStatus::Succeeded)),
                                "ConsistencyOracle: succeeded tenant payment {payment_hash} has no Succeeded LSP delivery"
                            );
                            ensure!(
                                deliveries.iter().all(|d| d.status.is_final()),
                                "ConsistencyOracle: succeeded tenant payment {payment_hash} has non-final LSP delivery"
                            );
                        }
                    }
                }
            }
        }

        // 2. Closed channel symmetry & on-chain spend verification.
        for (ep_a, ep_b, channel_id) in closed_channels {
            let state_a =
                endpoint_channel_state(harness, ep_a, channel_id)?.with_context(|| {
                    format!("ConsistencyOracle: missing closed channel {channel_id} on {ep_a:?}")
                })?;
            let state_b =
                endpoint_channel_state(harness, ep_b, channel_id)?.with_context(|| {
                    format!("ConsistencyOracle: missing closed channel {channel_id} on {ep_b:?}")
                })?;
            ensure!(
                state_a.is_closed() && state_b.is_closed(),
                "ConsistencyOracle: channel {channel_id} not closed on both endpoints ({ep_a:?}={:?}, {ep_b:?}={:?})",
                state_a.state,
                state_b.state
            );
            ensure!(
                state_a.shutdown_transaction_hash.is_some()
                    && state_a.shutdown_transaction_hash == state_b.shutdown_transaction_hash,
                "ConsistencyOracle: channel {channel_id} shutdown_transaction_hash mismatch ({ep_a:?}={:?}, {ep_b:?}={:?})",
                state_a.shutdown_transaction_hash,
                state_b.shutdown_transaction_hash
            );
            let close_tx = Hash256::from(
                state_a
                    .shutdown_transaction_hash
                    .clone()
                    .expect("verified Some"),
            );
            if let Some(funding_outpoint) = state_a
                .get_funding_transaction_outpoint()
                .or_else(|| state_b.get_funding_transaction_outpoint())
            {
                let funding_tx: Hash256 = funding_outpoint.tx_hash().into();
                ensure!(
                    harness.chain.funding_spend(funding_tx) == Some(close_tx),
                    "ConsistencyOracle: channel {channel_id} closing tx {close_tx} does not match on-chain funding spend {:?}",
                    harness.chain.funding_spend(funding_tx)
                );
            }
            let uncooperative = matches!(
                state_a.state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        || flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
            ) || matches!(
                state_b.state,
                ChannelState::Closed(flags)
                    if flags.contains(CloseFlags::UNCOOPERATIVE_LOCAL)
                        || flags.contains(CloseFlags::UNCOOPERATIVE_REMOTE)
            );
            if uncooperative {
                ensure!(
                    harness.chain.commitment_settled(close_tx),
                    "ConsistencyOracle: uncooperative close {close_tx} for channel {channel_id} is not settled on chain"
                );
            }
        }

        // 3 & 4. Zero stranded waiting_onchain_settlement + payment-hash index + cache integrity
        // across all online public nodes and all hosted tenant namespaces.
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            audit_store_scope(&store, &label)?;
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    audit_store_scope(&tenant_store, &label)?;
                }
            }
        }

        Ok(())
    }
}

fn audit_store_scope(store: &fnn::store::Store, label: &str) -> Result<()> {
    for state in store.get_all_channel_states() {
        let channel_id = state.get_id();
        ensure!(
            !state.is_waiting_onchain_settlement(),
            "ConsistencyOracle: {label} channel {channel_id} has stranded waiting_onchain_settlement"
        );
        if let Some(matches) = simulation::cached_channel_matches_disk(store, &channel_id) {
            ensure!(
                matches,
                "ConsistencyOracle: {label} channel {channel_id} cache diverges from disk"
            );
        }
        if state.state == ChannelState::ChannelReady {
            if let Some(outpoint) = state.get_funding_transaction_outpoint() {
                let indexed = simulation::indexed_funding_outpoints(store, &channel_id);
                ensure!(
                    indexed.contains(&outpoint),
                    "ConsistencyOracle: {label} ChannelReady {channel_id} funding outpoint missing from outpoint index"
                );
            }
        }
    }
    for session in store.get_all_payment_sessions() {
        if session.status == PaymentStatus::Failed {
            ensure!(
                session.payment_preimage().is_none(),
                "ConsistencyOracle: {label} failed payment {} leaked preimage in persisted session",
                session.payment_hash()
            );
        }
    }
    simulation::verify_payment_hash_index(store)
        .map_err(|err| anyhow::anyhow!("ConsistencyOracle: {label} payment-hash index: {err}"))?;
    audit_payment_sessions_no_invalid_onion(store, label)?;
    Ok(())
}

fn check_sqlite_integrity(db_path: &std::path::Path, label: &str) -> Result<()> {
    if !db_path.exists() {
        return Ok(());
    }
    let conn =
        rusqlite::Connection::open_with_flags(db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| {
                format!(
                    "StorageIntegrityOracle: open {} ({})",
                    label,
                    db_path.display()
                )
            })?;
    let quick: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .with_context(|| format!("StorageIntegrityOracle: PRAGMA quick_check on {label}"))?;
    ensure!(
        quick == "ok",
        "StorageIntegrityOracle: PRAGMA quick_check failed on {label}: {quick}"
    );
    let mut fk_stmt = conn
        .prepare("PRAGMA foreign_key_check")
        .with_context(|| format!("StorageIntegrityOracle: PRAGMA foreign_key_check on {label}"))?;
    let fk_rows = fk_stmt.query_map([], |_row| Ok(()))?.count();
    ensure!(
        fk_rows == 0,
        "StorageIntegrityOracle: PRAGMA foreign_key_check found {fk_rows} violation(s) on {label}"
    );
    Ok(())
}

/// Universal storage-integrity oracle executed at the end of every DST run:
/// checks SQLite `PRAGMA quick_check` / `foreign_key_check` on every node and external watchtower
/// database, audits cache-vs-disk & secondary index parity across public/tenant/LSP namespaces,
/// and verifies failed-payment preimage hygiene.
pub(crate) struct StorageIntegrityOracle;

impl StorageIntegrityOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        use fnn::lsp::TenantRegistryStore;

        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            let db_path = harness.storage_root.join(name).join("data.sqlite");
            check_sqlite_integrity(&db_path, &format!("node {name}"))?;
            if harness.node_available(node) {
                let store = harness.store(node)?;
                audit_store_scope(&store, &format!("node {name}"))?;
            }
        }
        if let Some(towers) = &harness.watchtowers {
            for tower in towers.iter().take(harness.peers.len()) {
                let db_path = harness.storage_root.join(tower.name()).join("data.sqlite");
                check_sqlite_integrity(&db_path, &format!("watchtower {}", tower.name()))?;
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    audit_store_scope(&tenant_store, &format!("tenant {ns:?}"))?;
                }
                let lsp_meta = store.namespaced(NodeNamespace::lsp_metadata());
                let tenants = lsp_meta.list_tenants().map_err(|err| {
                    anyhow::anyhow!("StorageIntegrityOracle: list_tenants: {err}")
                })?;
                for tenant in &tenants {
                    let fetched = lsp_meta.get_tenant(&tenant.tenant_id).map_err(|err| {
                        anyhow::anyhow!("StorageIntegrityOracle: get_tenant: {err}")
                    })?;
                    ensure!(
                        fetched.is_some(),
                        "StorageIntegrityOracle: tenant {} listed but missing via get_tenant",
                        tenant.tenant_id
                    );
                    let by_pubkey = lsp_meta
                        .tenant_id_by_tenant_pubkey(&tenant.tenant_pubkey)
                        .map_err(|err| {
                            anyhow::anyhow!(
                                "StorageIntegrityOracle: tenant_id_by_tenant_pubkey: {err}"
                            )
                        })?;
                    ensure!(
                        by_pubkey.as_ref() == Some(&tenant.tenant_id),
                        "StorageIntegrityOracle: tenant pubkey index mismatch for {}: got {by_pubkey:?}",
                        tenant.tenant_id
                    );
                    if let Some(root_pk) = tenant.root_signer_pubkey.as_ref() {
                        let by_root =
                            lsp_meta
                                .tenant_id_by_root_signer_pubkey(root_pk)
                                .map_err(|err| {
                                    anyhow::anyhow!(
                                    "StorageIntegrityOracle: tenant_id_by_root_signer_pubkey: {err}"
                                )
                                })?;
                        ensure!(
                            by_root.as_ref() == Some(&tenant.tenant_id),
                            "StorageIntegrityOracle: root signer index mismatch for {}: got {by_root:?}",
                            tenant.tenant_id
                        );
                    }
                }
                let pending = lsp_meta
                    .list_pending_lsp_payment_deliveries()
                    .map_err(|err| {
                        anyhow::anyhow!(
                            "StorageIntegrityOracle: list_pending_lsp_payment_deliveries: {err}"
                        )
                    })?;
                for delivery in pending {
                    let by_hash = lsp_meta
                        .list_lsp_payment_deliveries_by_payment_hash(&delivery.payment_hash)
                        .map_err(|err| {
                            anyhow::anyhow!(
                                "StorageIntegrityOracle: list_lsp_payment_deliveries_by_payment_hash: {err}"
                            )
                        })?;
                    ensure!(
                        by_hash.iter().any(|d| {
                            d.payment_hash == delivery.payment_hash
                                && d.tenant_id == delivery.tenant_id
                                && d.private_channel_id == delivery.private_channel_id
                        }),
                        "StorageIntegrityOracle: pending delivery {} for tenant {} missing from payment_hash index",
                        delivery.payment_hash,
                        delivery.tenant_id
                    );
                }
            }
        }
        Ok(())
    }
}

/// Hosted LSP channel conservation & TLC fulfillment symmetry oracle.
/// Audits drained `simulation::take_tlc_settlements()` (zero duplicate fulfillments, matching
/// offered/received amounts & payment hashes) and verifies LSP <-> hosted tenant balance,
/// TLC drain, and commitment-number mirror symmetry.
pub(crate) struct HostedChannelConservationOracle;

impl HostedChannelConservationOracle {
    pub(crate) fn audit(
        harness: &Harness,
        settlements: &[simulation::TlcSettlement],
    ) -> Result<()> {
        let mut offered: BTreeMap<(Hash256, fnn::fiber::types::Pubkey, u64), (Hash256, u128)> =
            BTreeMap::new();
        let mut received: BTreeMap<(Hash256, fnn::fiber::types::Pubkey, u64), (Hash256, u128)> =
            BTreeMap::new();
        for s in settlements {
            let key = (s.channel, s.node, s.id);
            let inserted = if s.offered {
                offered.insert(key, (s.payment, s.amount)).is_none()
            } else {
                received.insert(key, (s.payment, s.amount)).is_none()
            };
            ensure!(
                inserted,
                "HostedChannelConservationOracle: duplicate TLC fulfillment on channel={} node={:?} offered={} tlc_id={} payment={}",
                s.channel,
                s.node,
                s.offered,
                s.id,
                s.payment
            );
        }
        for (&(channel, offerer, id), &(payment, amount)) in &offered {
            let mut matched = 0usize;
            for (&(r_channel, receiver, r_id), &(r_payment, r_amount)) in &received {
                if r_channel == channel && r_id == id && receiver != offerer {
                    matched += 1;
                    ensure!(
                        r_payment == payment && r_amount == amount,
                        "HostedChannelConservationOracle: offered/received mismatch on channel={channel} tlc_id={id}: ({payment},{amount}) vs ({r_payment},{r_amount})"
                    );
                }
            }
            ensure!(
                matched <= 1,
                "HostedChannelConservationOracle: multiple receiving endpoints ({matched}) matched channel={channel} offerer={offerer:?} tlc_id={id}"
            );
        }

        let Some(lsp_node) = harness.lsp_node else {
            return Ok(());
        };
        if !harness.node_available(lsp_node) {
            return Ok(());
        }
        let lsp_store = harness.store(lsp_node)?;
        for ns in lsp_store.hosted_tenant_namespaces() {
            let tenant_store = lsp_store.namespaced(ns.clone());
            for tenant_ch in tenant_store.get_all_channel_states() {
                if tenant_ch.state != ChannelState::ChannelReady {
                    continue;
                }
                let channel_id = tenant_ch.get_id();
                let lsp_ch = lsp_store
                    .get_channel_actor_state(&channel_id)
                    .with_context(|| {
                        format!(
                            "HostedChannelConservationOracle: hosted channel {channel_id} in {ns:?} missing on LSP node"
                        )
                    })?;
                if lsp_ch.state != ChannelState::ChannelReady {
                    continue;
                }
                ensure!(
                    lsp_ch.get_local_balance() == tenant_ch.get_remote_balance()
                        && lsp_ch.get_remote_balance() == tenant_ch.get_local_balance(),
                    "HostedChannelConservationOracle: balance asymmetry on hosted channel {channel_id} ({ns:?}): lsp=[{},{}] tenant=[{},{}]",
                    lsp_ch.get_local_balance(),
                    lsp_ch.get_remote_balance(),
                    tenant_ch.get_local_balance(),
                    tenant_ch.get_remote_balance(),
                );
                let lsp_cn = lsp_ch.get_current_commitment_numbers();
                let tenant_cn = tenant_ch.get_current_commitment_numbers();
                ensure!(
                    lsp_cn.local == tenant_cn.remote && lsp_cn.remote == tenant_cn.local,
                    "HostedChannelConservationOracle: commitment number asymmetry on hosted channel {channel_id} ({ns:?}): lsp={lsp_cn:?} tenant={tenant_cn:?}",
                );
                ensure!(
                    !lsp_ch.any_tlc_pending() && !tenant_ch.any_tlc_pending(),
                    "HostedChannelConservationOracle: hosted channel {channel_id} ({ns:?}) still has pending TLCs after drain"
                );
            }
        }
        Ok(())
    }
}

/// Global Sphinx error-decoding oracle asserting that honest nodes never decode
/// `TlcErrorCode::InvalidOnionError` on any payment session or attempt.
pub(crate) struct OnionErrorOracle;

impl OnionErrorOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            let store = harness.store(node)?;
            let label = format!("node {name}");
            audit_payment_sessions_no_invalid_onion(&store, &label)?;
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                let store = harness.store(lsp_node)?;
                for ns in store.hosted_tenant_namespaces() {
                    let tenant_store = store.namespaced(ns.clone());
                    let label = format!("tenant {ns:?}");
                    audit_payment_sessions_no_invalid_onion(&tenant_store, &label)?;
                }
            }
        }
        Ok(())
    }
}

pub(crate) fn audit_payment_sessions_no_invalid_onion(
    store: &fnn::store::Store,
    label: &str,
) -> Result<()> {
    for session in store.get_all_payment_sessions() {
        let payment_hash = session.payment_hash();
        ensure!(
            session.last_error_code != Some(TlcErrorCode::InvalidOnionError)
                && !session
                    .last_error
                    .as_deref()
                    .is_some_and(|err| err.contains("InvalidOnionError")),
            "OnionErrorOracle: {label} payment {payment_hash} decoded InvalidOnionError (code={:?}, last_error={:?})",
            session.last_error_code,
            session.last_error
        );
        for attempt in session.attempts() {
            ensure!(
                !attempt
                    .last_error
                    .as_deref()
                    .is_some_and(|err| err.contains("InvalidOnionError")),
                "OnionErrorOracle: {label} payment {payment_hash} attempt {} decoded InvalidOnionError (last_error={:?})",
                attempt.id,
                attempt.last_error
            );
        }
    }
    Ok(())
}

/// Global watchtower watch-set oracle asserting that every online node's ready (active) channels
/// remain present in its enabled watchtower's durable store.
///
/// Catches bugs where unrelated lifecycle events (such as pruning an expired pending offer whose
/// `temporary_channel_id` collides with an active channel) accidentally call
/// `remove_watch_channel` on a live funded channel.
pub(crate) struct WatchtowerWatchSetOracle;

impl WatchtowerWatchSetOracle {
    pub(crate) fn audit(harness: &Harness) -> Result<()> {
        let Some(towers) = &harness.watchtowers else {
            return Ok(());
        };
        for (node, tower) in towers.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) || !*tower.enabled.borrow() {
                continue;
            }
            let Some(tower_store) = tower.store.borrow().clone() else {
                continue;
            };
            let all_watched = tower_store.get_watch_channels_with_nodes();
            let watched: std::collections::BTreeSet<Hash256> = all_watched
                .iter()
                .filter(|(owner, _)| *owner == NodeId::local())
                .map(|(_, data)| data.channel_id)
                .collect();
            let node_store = harness.store(node)?;
            for state in node_store.get_all_channel_states() {
                if state.state == ChannelState::ChannelReady {
                    let channel_id = state.get_id();
                    ensure!(
                        watched.contains(&channel_id),
                        "WatchtowerWatchSetOracle: node {} active ChannelReady channel {channel_id} is missing from {} watchtower store (watched={watched:?})",
                        NAMES[node],
                        tower.name(),
                    );
                }
            }
            if harness.lsp_node == Some(node) {
                use fnn::lsp::TenantRegistryStore;
                let lsp_meta = node_store.namespaced(NodeNamespace::lsp_metadata());
                let hosted_watched_rows = node_store.get_watch_channels_with_nodes();
                if let Ok(tenants) = lsp_meta.list_tenants() {
                    for tenant in tenants {
                        let tenant_node_id =
                            fnn::lsp::tenant_watchtower_node_id(&tenant.tenant_pubkey);
                        let tenant_watched: BTreeSet<Hash256> = hosted_watched_rows
                            .iter()
                            .filter(|(owner, _)| *owner == tenant_node_id)
                            .map(|(_, data)| data.channel_id)
                            .collect();
                        let tenant_store = node_store
                            .namespaced(NodeNamespace::hosted_tenant(tenant.tenant_id.as_str()));
                        for state in tenant_store.get_all_channel_states() {
                            if state.state == ChannelState::ChannelReady {
                                let channel_id = state.get_id();
                                ensure!(
                                    tenant_watched.contains(&channel_id),
                                    "WatchtowerWatchSetOracle: hosted tenant {} active ChannelReady channel {channel_id} is missing from LSP watchtower store under {tenant_node_id:?}",
                                    tenant.tenant_id,
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// Hosted LSP tenant lifecycle oracle verifying that finalized force-closed channels do not pin
/// a hosted tenant in an active/non-evictable state.
#[allow(dead_code)]
pub(crate) struct HostedTenantIdleOracle;

#[allow(dead_code)]
impl HostedTenantIdleOracle {
    pub(crate) fn assert_tenant_evicted(harness: &mut Harness, tenant_id: &TenantId) -> Result<()> {
        let lsp_node = harness
            .lsp_node
            .context("HostedTenantIdleOracle requires a configured LSP node")?;
        let store = harness.store(lsp_node)?;
        let tenant_store = store.namespaced(NodeNamespace::hosted_tenant(tenant_id.as_str()));
        for state in tenant_store.get_all_channel_states() {
            ensure!(
                state.is_closed() && !state.is_waiting_onchain_settlement(),
                "HostedTenantIdleOracle: tenant {tenant_id} still has non-final channel {} ({:?})",
                state.get_id(),
                state.state
            );
        }
        let active = harness.sample_resources_exact()?.lsp_active_tenants;
        ensure!(
            active == 0,
            "HostedTenantIdleOracle: tenant {tenant_id} remained pinned in active LSP runtimes (active_tenants={active}) after all channels finalized"
        );
        Ok(())
    }
}
