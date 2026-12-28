//! Tracing `ERROR` capture and secret-hygiene scanning for `fiber-dst`.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::sync::{Arc, Mutex};

use anyhow::{bail, Result};
use fnn::fiber::graph::NetworkGraphStateStore;
#[cfg(test)]
use fnn::fiber::Hash256;
use fnn::simulation;
use fnn::store::Store;
use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::filter::EnvFilter;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

use super::CoverageTracker;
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
    (
        "invalid watch channel signing keys",
        "watchtower store rejected internal watch channel signing keys",
    ),
    (
        "invalid remote settlement signing keys",
        "watchtower store rejected internal remote settlement signing keys",
    ),
    (
        "invalid local settlement signing keys",
        "watchtower store rejected internal local settlement signing keys",
    ),
    (
        "Failed to retain remote settlement",
        "watchtower failed to persist pending remote settlement snapshot",
    ),
    (
        "CreatePreimage with wrong preimage",
        "internal actor submitted mismatched preimage to watchtower",
    ),
];

/// Patterns of `WARN`-level logs emitted by production Fiber actors that indicate silent
/// invariant/settlement corruption rather than transient transport/disk chaos.
const FORBIDDEN_WARN_PATTERNS: &[(&str, &str)] = &[
    (
        "Settlement direction mismatch for channel",
        "on-chain settlement direction disagreed with local channel state",
    ),
    (
        "Skipping invalid settlement snapshot",
        "invalid settlement snapshot persisted or fed to watchtower",
    ),
    (
        "Ignoring mismatched on-chain settlement identity for channel",
        "mismatched on-chain settlement identity detected during reconciliation",
    ),
    (
        "local fulfill preimage does not match on-chain preimage",
        "local fulfill preimage diverged from confirmed on-chain preimage",
    ),
];

/// Collected `ERROR` (or forbidden `WARN`) event captured during a single deterministic simulation run.
#[derive(Clone, Debug)]
pub(crate) struct CapturedError {
    pub(crate) level: Level,
    pub(crate) target: String,
    pub(crate) message: String,
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: String,
    has_message: bool,
}

impl MessageVisitor {
    fn render(&mut self, event: &Event<'_>) -> &str {
        self.message.clear();
        self.fields.clear();
        self.has_message = false;
        event.record(self);
        if self.has_message {
            if !self.fields.is_empty() {
                self.message.push(' ');
                self.message.push_str(&self.fields);
            }
            &self.message
        } else {
            &self.fields
        }
    }

    fn field_output(&mut self, field: &Field) -> &mut String {
        if field.name() == "message" {
            self.has_message = true;
            self.message.clear();
            &mut self.message
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            self.fields.push_str(field.name());
            self.fields.push('=');
            &mut self.fields
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        write!(self.field_output(field), "{value:?}").expect("format tracing field");
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        self.field_output(field).push_str(value);
    }
}

thread_local! {
    static LOG_BUFFER: RefCell<MessageVisitor> = RefCell::default();
}

#[derive(Default)]
pub(super) struct LogSecrets {
    registered: Vec<(String, String)>,
    registered_hex: HashMap<[u8; 32], Vec<usize>>,
    other: Vec<usize>,
    pub(super) logged_hex: HashSet<[u8; 32]>,
    pub(super) logged_long_hex: HashSet<String>,
    pub(super) logged_hex_non_trace: HashSet<[u8; 32]>,
    pub(super) logged_long_hex_non_trace: HashSet<String>,
}

pub(super) fn contains_ascii_case_insensitive(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() || haystack.len() < needle_lower.len() {
        return false;
    }
    haystack
        .as_bytes()
        .windows(needle_lower.len())
        .any(|win| win.eq_ignore_ascii_case(needle_lower.as_bytes()))
}

pub(super) fn decode_64_hex(hex: &[u8]) -> Option<[u8; 32]> {
    let mut bytes = [0; 32];
    (hex.len() == 64 && hex::decode_to_slice(hex, &mut bytes).is_ok()).then_some(bytes)
}

impl LogSecrets {
    pub(super) fn register(&mut self, secrets: &[(String, String)]) {
        for (label, secret) in secrets {
            if secret.is_empty() {
                continue;
            }
            let lower = secret.to_ascii_lowercase();
            let index = self.registered.len();
            if let Some(bytes) = decode_64_hex(lower.as_bytes()) {
                self.registered_hex.entry(bytes).or_default().push(index);
            } else {
                self.other.push(index);
            }
            self.registered.push((label.clone(), lower));
        }
    }

    pub(super) fn scan(&mut self, rendered: &str, is_trace: bool) -> Option<&str> {
        let mut first = None;
        if rendered.len() >= 64 {
            for token in rendered.as_bytes().split(|byte| !byte.is_ascii_hexdigit()) {
                if token.len() > 64 {
                    if let Ok(s) = std::str::from_utf8(token) {
                        let lower = s.to_ascii_lowercase();
                        // A registered secret can appear as a substring of a longer hexadecimal
                        // run (including uppercase `{:X}` formatting). Lowercasing `token` once
                        // lets us use std's SIMD `str::contains` instead of byte-wise windows.
                        let matching = self
                            .registered
                            .iter()
                            .position(|(_, secret)| lower.contains(secret.as_str()));
                        first = first.into_iter().chain(matching).min();
                        if !is_trace {
                            self.logged_long_hex_non_trace.insert(lower.clone());
                        }
                        self.logged_long_hex.insert(lower);
                    }
                } else if let Some(bytes) = decode_64_hex(token) {
                    if !is_trace {
                        self.logged_hex_non_trace.insert(bytes);
                    }
                    self.logged_hex.insert(bytes);
                    if let Some(indices) = self.registered_hex.get(&bytes) {
                        let matching = indices.iter().copied().find(|&index| {
                            self.registered[index]
                                .1
                                .as_bytes()
                                .eq_ignore_ascii_case(token)
                        });
                        first = first.into_iter().chain(matching).min();
                    }
                }
            }
        }
        if !self.other.is_empty() {
            let rendered_lower = rendered.to_ascii_lowercase();
            let matching = self
                .other
                .iter()
                .copied()
                .find(|&index| rendered_lower.contains(self.registered[index].1.as_str()));
            first = first.into_iter().chain(matching).min();
        }
        first.map(|index| self.registered[index].0.as_str())
    }
}

/// Collects all `tracing::Level::ERROR` events and scans retained tracing events for leaked secrets.
#[derive(Clone, Default)]
pub(crate) struct ErrorOracle {
    errors: Arc<Mutex<Vec<CapturedError>>>,
    secrets: Arc<Mutex<LogSecrets>>,
    secret_leaks: Arc<Mutex<Vec<String>>>,
}

impl ErrorOracle {
    fn layer(&self) -> ErrorOracleLayer {
        ErrorOracleLayer {
            errors: self.errors.clone(),
            secrets: self.secrets.clone(),
            secret_leaks: self.secret_leaks.clone(),
        }
    }

    /// Register secret hex strings (node private keys, SDK root/funding keys, Biscuit root seed)
    /// to detect leaks in retained tracing events.
    pub(crate) fn register_secrets(&self, secrets: &[(String, String)]) {
        self.secrets
            .lock()
            .expect("log secrets lock")
            .register(secrets);
    }

    /// Register a 32-byte payment preimage so any plaintext appearance in tracing logs
    /// (with or without `0x` prefix, across all levels) is caught immediately.
    #[cfg(test)]
    pub(crate) fn register_payment_preimage(&self, label: impl Into<String>, preimage: Hash256) {
        let hex_str = hex::encode(preimage.as_ref());
        self.register_secrets(&[(label.into(), hex_str)]);
    }

    /// Check captured `ERROR` and forbidden `WARN` events against protocol-violation patterns and
    /// verify zero secret leaks across all tracing logs, logical traces, wallet session files, and
    /// unpaid hold-invoice preimages.
    /// Any `Actor unexpectedly panicked` fails unless a matching fatal injected SQLite disk fault
    /// class actually fired during the run (`disk_fault_mask` from `Disk::hit_fault_mask()`).
    pub(crate) fn check(
        &self,
        disk_fault_mask: u16,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        use crate::sqlite_vfs::DiskFault;

        let leaks = self.secret_leaks.lock().expect("secret leak lock");
        if let Some(first) = leaks.first() {
            coverage.record_never_violation("never:secret_hygiene_violation");
            bail!("SecretHygieneOracle caught secret leak in tracing logs: {first}");
        }
        drop(leaks);
        let nonce_reuses = fnn::simulation::musig2_nonce_reuses();
        if let Some((pubnonce, first, second)) = nonce_reuses.first() {
            coverage.record_never_violation("never:musig2_nonce_reuse");
            bail!(
                "MuSig2NonceOracle caught {} nonce reuse violation(s): pubnonce=0x{} ctx1=0x{} ctx2=0x{}",
                nonce_reuses.len(),
                hex::encode(pubnonce),
                hex::encode(first),
                hex::encode(second),
            );
        }
        let io_mask = DiskFault::WriteIo.bit()
            | DiskFault::TornWrite.bit()
            | DiskFault::SyncIo.bit()
            | DiskFault::ReadIo.bit();
        let full_mask = DiskFault::DiskFull.bit();
        let locked_mask = DiskFault::Locked.bit();
        let corrupt_mask = DiskFault::SilentBitrot.bit()
            | DiskFault::PhantomWrite.bit()
            | DiskFault::MisdirectPage.bit();
        let any_fatal_disk_fault =
            (disk_fault_mask & (io_mask | full_mask | locked_mask | corrupt_mask)) != 0;
        let errors = self.errors.lock().expect("error oracle lock");
        for entry in errors.iter() {
            if entry.level == Level::WARN {
                for &(pattern, reason) in FORBIDDEN_WARN_PATTERNS {
                    if entry.message.contains(pattern) {
                        coverage.record_never_violation("never:forbidden_error_log");
                        bail!(
                            "ErrorOracle caught forbidden warning ({reason}): [{}] {}",
                            entry.target,
                            entry.message
                        );
                    }
                }
                continue;
            }
            let is_injected_sqlite_poison_cascade = any_fatal_disk_fault
                && entry.message.contains("lock poisoned")
                && ((entry.target.starts_with("fnn::actors")
                    && entry.message.contains("Actor unexpectedly panicked"))
                    || (entry.target == "fnn::watchtower::actor"
                        && entry.message.contains(
                            "Watchtower periodic check panicked while processing channel:",
                        )));
            for &(pattern, reason) in FORBIDDEN_ERROR_PATTERNS {
                if entry.message.contains(pattern)
                    && !(pattern == "lock poisoned" && is_injected_sqlite_poison_cascade)
                {
                    coverage.record_never_violation("never:forbidden_error_log");
                    bail!(
                        "ErrorOracle caught forbidden error ({reason}): [{}] {}",
                        entry.target,
                        entry.message
                    );
                }
            }
            if entry.message.contains("Actor unexpectedly panicked")
                || entry.message.contains("Watchtower periodic check panicked")
            {
                let matches_io = (disk_fault_mask & io_mask) != 0
                    && (entry.message.contains("disk I/O error")
                        || entry.message.contains("SQLITE_IOERR"));
                let matches_full = (disk_fault_mask & full_mask) != 0
                    && (entry.message.contains("database or disk is full")
                        || entry.message.contains("SQLITE_FULL"));
                let matches_locked = (disk_fault_mask & locked_mask) != 0
                    && (entry.message.contains("database is locked")
                        || entry.message.contains("database table is locked")
                        || entry.message.contains("SQLITE_LOCKED"));
                let matches_corrupt = (disk_fault_mask & corrupt_mask) != 0
                    && (entry.message.contains("database disk image is malformed")
                        || entry.message.contains("SQLITE_CORRUPT")
                        || entry.message.contains("file is not a database"));
                if !(matches_io
                    || matches_full
                    || matches_locked
                    || matches_corrupt
                    || is_injected_sqlite_poison_cascade)
                {
                    coverage.record_never_violation("never:unexpected_actor_panic");
                    bail!(
                        "ErrorOracle caught unexpected actor panic (disk_fault_mask=0x{disk_fault_mask:04x}): [{}] {}",
                        entry.target,
                        entry.message
                    );
                }
            }
        }
        Ok(())
    }

    /// Post-run secret hygiene audit over logical trace lines, persisted `session_state.json`
    /// wallet files, `PaymentSession.last_error` strings, and unrevealed hold-invoice preimages.
    pub(crate) fn audit_secret_hygiene(
        &self,
        harness: &Harness,
        trace: &crate::host::Trace,
        coverage: &CoverageTracker,
    ) -> Result<()> {
        let mut secrets = harness.secrets.clone();
        // Also collect preimages for any invoice not in `Paid` state (must never leak in trace or
        // error logs before settlement).
        let _suppress = simulation::MarkSuppressionGuard::new();
        let mut log_only_preimages: Vec<(String, String)> = Vec::new();
        let collect_all_preimages =
            |scope: &str, store: &Store, out: &mut Vec<(String, String)>| {
                for (hash, preimage) in simulation::all_stored_preimages(store) {
                    out.push((
                        format!("stored_preimage_{scope}_{hash}"),
                        hex::encode(preimage.as_ref()),
                    ));
                }
            };
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                for (hash, preimage) in simulation::unpaid_invoice_preimages(&store) {
                    secrets.push((
                        format!("unpaid_preimage_{name}_{hash}"),
                        hex::encode(preimage.as_ref()),
                    ));
                }
                collect_all_preimages(name, &store, &mut log_only_preimages);
            }
        }
        if let Some(towers) = &harness.watchtowers {
            for tower in towers.iter().take(harness.peers.len()) {
                if let Some(tstore) = tower.store.borrow().clone() {
                    collect_all_preimages(tower.name(), &tstore, &mut log_only_preimages);
                }
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns.clone());
                        for (hash, preimage) in simulation::unpaid_invoice_preimages(&tstore) {
                            secrets.push((
                                format!("unpaid_preimage_{ns:?}_{hash}"),
                                hex::encode(preimage.as_ref()),
                            ));
                        }
                        collect_all_preimages(
                            &format!("{ns:?}"),
                            &tstore,
                            &mut log_only_preimages,
                        );
                    }
                }
            }
        }

        let secrets_lower: Vec<(String, String)> = secrets
            .into_iter()
            .filter(|(_, s)| !s.is_empty())
            .map(|(label, s)| (label, s.to_ascii_lowercase()))
            .collect();
        let log_preimages_lower: Vec<(String, String)> = log_only_preimages
            .into_iter()
            .filter(|(_, s)| !s.is_empty())
            .map(|(label, s)| (label, s.to_ascii_lowercase()))
            .collect();

        if let Some(label) = trace.audit_secrets(&secrets_lower) {
            coverage.record_never_violation("never:secret_hygiene_violation");
            bail!("SecretHygieneOracle: secret {label} leaked into trace line");
        }
        // Scan captured ERROR entries and retained 64-hex tokens for unrevealed preimages.
        {
            let errors = self.errors.lock().expect("error oracle lock");
            for entry in errors.iter() {
                for (label, secret_hex) in &secrets_lower {
                    if contains_ascii_case_insensitive(&entry.message, secret_hex) {
                        coverage.record_never_violation("never:secret_hygiene_violation");
                        bail!(
                            "SecretHygieneOracle: secret {label} leaked into ERROR log [{}]",
                            entry.target
                        );
                    }
                }
            }
        }
        {
            let logged = self.secrets.lock().expect("log secrets lock");
            for (label, lower) in &secrets_lower {
                if decode_64_hex(lower.as_bytes())
                    .is_some_and(|bytes| logged.logged_hex.contains(&bytes))
                    || logged
                        .logged_long_hex
                        .iter()
                        .any(|blob| blob.contains(lower.as_str()))
                {
                    coverage.record_never_violation("never:secret_hygiene_violation");
                    bail!(
                        "SecretHygieneOracle: secret {label} leaked into tracing logs across levels"
                    );
                }
            }
            for (label, lower) in &log_preimages_lower {
                if decode_64_hex(lower.as_bytes())
                    .is_some_and(|bytes| logged.logged_hex_non_trace.contains(&bytes))
                    || logged
                        .logged_long_hex_non_trace
                        .iter()
                        .any(|blob| blob.contains(lower.as_str()))
                {
                    coverage.record_never_violation("never:secret_hygiene_violation");
                    bail!(
                        "SecretHygieneOracle: preimage {label} leaked into info/debug/warn/error tracing logs"
                    );
                }
            }
        }
        // Scan persisted `PaymentSession.last_error`, `Attempt.last_error`, and
        // `CchOrder.failure_reason` across all public nodes and hosted tenant namespaces.
        let scan_store_errors = |scope: &str, store: &Store| -> Result<()> {
            for session in store.get_all_payment_sessions() {
                if let Some(err) = session.last_error.as_deref() {
                    for (label, secret_hex) in &secrets_lower {
                        if contains_ascii_case_insensitive(err, secret_hex) {
                            coverage.record_never_violation("never:secret_hygiene_violation");
                            bail!(
                                "SecretHygieneOracle: secret {label} leaked into {scope} PaymentSession.last_error"
                            );
                        }
                    }
                }
                for attempt in store.get_attempts(session.session_key()) {
                    if let Some(err) = attempt.last_error.as_deref() {
                        for (label, secret_hex) in &secrets_lower {
                            if contains_ascii_case_insensitive(err, secret_hex) {
                                coverage.record_never_violation("never:secret_hygiene_violation");
                                bail!(
                                    "SecretHygieneOracle: secret {label} leaked into {scope} Attempt.last_error"
                                );
                            }
                        }
                    }
                }
            }
            use fnn::cch::CchOrderStore;
            for hash in store.get_cch_order_keys_iter() {
                if let Ok(order) = store.get_cch_order(&hash) {
                    if let Some(reason) = order.failure_reason.as_deref() {
                        for (label, secret_hex) in &secrets_lower {
                            if contains_ascii_case_insensitive(reason, secret_hex) {
                                coverage.record_never_violation("never:secret_hygiene_violation");
                                bail!(
                                    "SecretHygieneOracle: secret {label} leaked into {scope} CchOrder.failure_reason for {hash}"
                                );
                            }
                        }
                    }
                }
            }
            Ok(())
        };
        for (node, name) in NAMES.iter().enumerate().take(harness.peers.len()) {
            if !harness.node_available(node) {
                continue;
            }
            if let Ok(store) = harness.store(node) {
                scan_store_errors(name, &store)?;
            }
        }
        if let Some(lsp_node) = harness.lsp_node {
            if harness.node_available(lsp_node) {
                if let Ok(store) = harness.store(lsp_node) {
                    for ns in store.hosted_tenant_namespaces() {
                        let tstore = store.namespaced(ns.clone());
                        scan_store_errors(&format!("tenant:{ns:?}"), &tstore)?;
                    }
                    use fnn::lsp::{LspPaymentDeliveryStatus, LspPaymentDeliveryStore};
                    let lsp_meta = store.namespaced(fnn::store::NodeNamespace::lsp_metadata());
                    if let Ok(deliveries) = lsp_meta.list_lsp_payment_deliveries() {
                        for delivery in deliveries {
                            if let LspPaymentDeliveryStatus::Failed { reason } = &delivery.status {
                                for (label, secret_hex) in &secrets_lower {
                                    if contains_ascii_case_insensitive(reason, secret_hex) {
                                        coverage.record_never_violation(
                                            "never:secret_hygiene_violation",
                                        );
                                        bail!(
                                            "SecretHygieneOracle: secret {label} leaked into LspPaymentDeliveryStatus::Failed reason for {}",
                                            delivery.payment_hash
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        for wallet_dir in &harness.wallet_dirs {
            let session_path = wallet_dir.join("session_state.json");
            if let Ok(contents) = std::fs::read_to_string(&session_path) {
                for (label, secret_hex) in &secrets_lower {
                    if contains_ascii_case_insensitive(&contents, secret_hex) {
                        coverage.record_never_violation("never:secret_hygiene_violation");
                        bail!(
                            "SecretHygieneOracle: secret {label} leaked into {}",
                            session_path.display()
                        );
                    }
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

struct ErrorOracleLayer {
    errors: Arc<Mutex<Vec<CapturedError>>>,
    secrets: Arc<Mutex<LogSecrets>>,
    secret_leaks: Arc<Mutex<Vec<String>>>,
}

impl ErrorOracleLayer {
    fn record_event(&self, event: &Event<'_>, visitor: &mut MessageVisitor) {
        let level = *event.metadata().level();
        let target = event.metadata().target();
        let rendered = visitor.render(event);
        let mut secrets = self.secrets.lock().expect("log secrets lock");
        if let Some(label) = secrets.scan(rendered, level == Level::TRACE) {
            self.secret_leaks
                .lock()
                .expect("secret leak lock")
                .push(format!("secret {label} appeared in [{level}] {target}"));
        }
        drop(secrets);
        if level == Level::ERROR
            || (level == Level::WARN
                && FORBIDDEN_WARN_PATTERNS
                    .iter()
                    .any(|&(pat, _)| rendered.contains(pat)))
        {
            self.errors
                .lock()
                .expect("error oracle lock")
                .push(CapturedError {
                    level,
                    target: target.to_owned(),
                    message: rendered.to_owned(),
                });
        }
    }
}

impl<S: Subscriber> Layer<S> for ErrorOracleLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        LOG_BUFFER.with(|buffer| {
            if let Ok(mut visitor) = buffer.try_borrow_mut() {
                self.record_event(event, &mut visitor);
            } else {
                self.record_event(event, &mut MessageVisitor::default());
            }
        });
    }
}

/// Install a scoped thread-local subscriber carrying `ErrorOracleLayer` (plus an optional
/// `RUST_LOG` stderr fmt layer when `RUST_LOG` is set) for the duration of `f`. The oracle
/// scans every event regardless of the formatter's filter.
pub(crate) fn with_error_oracle<T>(f: impl FnOnce(ErrorOracle) -> T) -> T {
    let oracle = ErrorOracle::default();
    let subscriber = tracing_subscriber::registry().with(oracle.layer());
    if let Ok(filter) = EnvFilter::try_from_default_env() {
        let subscriber = subscriber.with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_filter(filter),
        );
        tracing::subscriber::with_default(subscriber, || f(oracle))
    } else {
        tracing::subscriber::with_default(subscriber, || f(oracle))
    }
}
