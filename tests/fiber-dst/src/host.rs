#[cfg(test)]
mod tests;

use std::cell::{Cell, RefCell};
use std::collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use fnn::fiber::gossip::{SimulatedGossipHandle, SimulatedGossipTransport};
use fnn::fiber::network::{
    P2pMultiaddr, P2pProtocolId, P2pServiceControl, P2pSessionId, P2pTargetProtocol,
    PeerFrameBytes, PeerSession,
};
use fnn::fiber::types::{
    BroadcastMessageWithTimestamp, FiberChannelMessage, FiberMessage, GossipMessage,
};
use fnn::fiber::{
    FiberActorCommand, FiberConfig, NetworkActorMessage, NetworkServiceEvent, Privkey, Pubkey,
    PublicNetworkEvent,
};
use fnn::fiber_types::Hash256;
use fnn::store::{open_store_with_migration, Store};
use fnn::watchtower::WatchtowerMessage;
use ractor::ActorRef;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use turmoil::net::{TcpListener, TcpStream};

use crate::chain::SimulatedChain;
use crate::chain_fault::SimulatedChainAccess;
use crate::lsp::{serve_lsp_rpc, LspHandle, LspHostConfig};
use crate::lsp_runtime::start_lsp_runtime;
use crate::sqlite_vfs::SimulatedDisk;
use crate::tower::{Tower, TowerMode};

struct SimulatedSessionHandle {
    sender: mpsc::Sender<PeerFrameBytes>,
    blocked: Arc<AtomicU64>,
    reset: watch::Sender<()>,
}

#[derive(Default)]
struct SimulatedP2pControl {
    next_session_id: AtomicU64,
    sessions: Mutex<HashMap<P2pSessionId, SimulatedSessionHandle>>,
}

impl SimulatedP2pControl {
    fn register_session(
        &self,
        sender: mpsc::Sender<PeerFrameBytes>,
        blocked: Arc<AtomicU64>,
        reset: watch::Sender<()>,
    ) -> P2pSessionId {
        let id =
            P2pSessionId::from(self.next_session_id.fetch_add(1, Ordering::Relaxed) as usize + 1);
        self.sessions
            .lock()
            .expect("simulated p2p sessions lock")
            .insert(
                id,
                SimulatedSessionHandle {
                    sender,
                    blocked,
                    reset,
                },
            );
        id
    }

    fn unregister_session(&self, id: P2pSessionId) {
        self.sessions
            .lock()
            .expect("simulated p2p sessions lock")
            .remove(&id);
    }
}

#[async_trait::async_trait]
impl P2pServiceControl for SimulatedP2pControl {
    async fn send_message_to(
        &self,
        session_id: P2pSessionId,
        _proto_id: P2pProtocolId,
        data: PeerFrameBytes,
    ) -> fnn::Result<()> {
        let target = {
            let sessions = self.sessions.lock().expect("simulated p2p sessions lock");
            sessions
                .get(&session_id)
                .map(|s| (s.sender.clone(), s.blocked.clone()))
        };
        let Some((sender, blocked)) = target else {
            // Match Tentacle's async ServiceAsyncControl: sending to a concurrently-closed
            // session before PeerDisconnected is processed does not error the actor.
            return Ok(());
        };
        match sender.try_send(data) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(data)) => {
                blocked.fetch_add(1, Ordering::Relaxed);
                let _ = sender.send(data).await;
                Ok(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Ok(()),
        }
    }

    async fn disconnect(&self, session_id: P2pSessionId) -> fnn::Result<()> {
        let reset = {
            let sessions = self.sessions.lock().expect("simulated p2p sessions lock");
            sessions.get(&session_id).map(|s| s.reset.clone())
        };
        if let Some(reset) = reset {
            let _ = reset.send(());
        }
        Ok(())
    }

    async fn dial(&self, _address: P2pMultiaddr, _target: P2pTargetProtocol) -> fnn::Result<()> {
        Ok(())
    }

    async fn close(&self) -> fnn::Result<()> {
        let resets: Vec<_> = {
            let mut sessions = self.sessions.lock().expect("simulated p2p sessions lock");
            sessions.drain().map(|(_, s)| s.reset).collect()
        };
        for reset in resets {
            let _ = reset.send(());
        }
        Ok(())
    }
}

const PORT: u16 = 7100;
const GOSSIP_PORT: u16 = 7400;
const RECONNECT_DELAY: Duration = Duration::from_millis(25);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(100);
const MAX_FRAME_SIZE: usize = fnn::fiber::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE;
const QUEUE_FRAMES: usize = 1;
const CLOG_QUEUE_LIMIT: usize = 8;

/// Deterministic mutation mode for live-frame wire byte corruption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CorruptBytesMode {
    BitFlip,
    ZeroSlice,
    Shuffle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CorruptBytesRule {
    pub mode: CorruptBytesMode,
    pub seed: u64,
    pub remaining: usize,
}

#[derive(Default)]
struct SimulatedGossipLinkTransport {
    next_session_id: AtomicU64,
    sessions: Mutex<HashMap<usize, mpsc::UnboundedSender<Vec<u8>>>>,
}

impl SimulatedGossipLinkTransport {
    fn register_session(&self, sender: mpsc::UnboundedSender<Vec<u8>>) -> usize {
        let id = self.next_session_id.fetch_add(1, Ordering::Relaxed) as usize + 1;
        self.sessions
            .lock()
            .expect("simulated gossip sessions lock")
            .insert(id, sender);
        id
    }

    fn unregister_session(&self, id: usize) {
        self.sessions
            .lock()
            .expect("simulated gossip sessions lock")
            .remove(&id);
    }
}

impl SimulatedGossipTransport for SimulatedGossipLinkTransport {
    fn send_gossip(&self, session_id: P2pSessionId, message: GossipMessage) -> fnn::Result<()> {
        let sender = self
            .sessions
            .lock()
            .expect("simulated gossip sessions lock")
            .get(&session_id.value())
            .cloned();
        if let Some(sender) = sender {
            let bytes = message.to_molecule_bytes().to_vec();
            let _ = sender.send(bytes);
        }
        Ok(())
    }
}

/// Controls how much of the logical event trace is retained in memory.
///
/// All three modes compute the exact same streaming `blake2b-256` (`CkbHash`) digest over
/// every recorded event line, so `trace_digest` is bit-for-bit identical across modes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TraceMode {
    /// Retain every event line in memory (default for `random`, `fixture`, and `replay.rs`).
    #[default]
    Full,
    /// Retain only a rolling tail ring buffer (512 lines) plus streaming digest and secret checks.
    Short,
    /// Zero-allocation streaming digest + 128-line tail ring buffer for failure context dumps.
    Digest,
}

impl TraceMode {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "full" => Ok(Self::Full),
            "short" => Ok(Self::Short),
            "digest" => Ok(Self::Digest),
            other => bail!("invalid --trace mode '{other}' (expected: full, short, digest)"),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Short => "short",
            Self::Digest => "digest",
        }
    }

    const fn ring_capacity(self) -> usize {
        match self {
            Self::Full => 0,
            Self::Short => 512,
            Self::Digest => 128,
        }
    }
}

/// Scoped live watcher capturing every trace line containing `needle` regardless of `TraceMode`
/// (`Full`, `Short`, or `Digest`), so oracle assertions never lose events to ring-buffer eviction.
pub(crate) struct TraceWatch {
    lines: Rc<RefCell<Vec<String>>>,
}

impl TraceWatch {
    pub(crate) fn matches(&self) -> Vec<String> {
        self.lines.borrow().clone()
    }

    pub(crate) fn any(&self, pred: impl Fn(&str) -> bool) -> bool {
        self.lines.borrow().iter().any(|l| pred(l))
    }
}

struct TraceInner {
    mode: TraceMode,
    hasher: Option<ckb_hash::Blake2b>,
    finalized_digest: Option<String>,
    total_count: usize,
    lines: Vec<String>,
    tail: VecDeque<(usize, String)>,
    scratch: String,
    oracle_violation: Option<String>,
    registered_other_lower: Vec<(String, String)>,
    leaked_secret: Option<String>,
    seen_64_hex: HashSet<[u8; 32]>,
    seen_long_hex: HashSet<String>,
    watchers: Vec<(&'static str, Weak<RefCell<Vec<String>>>)>,
}

impl Default for TraceInner {
    fn default() -> Self {
        Self::new(TraceMode::Full)
    }
}

impl TraceInner {
    fn new(mode: TraceMode) -> Self {
        Self {
            mode,
            hasher: Some(ckb_hash::new_blake2b()),
            finalized_digest: None,
            total_count: 0,
            lines: Vec::new(),
            tail: VecDeque::with_capacity(mode.ring_capacity()),
            scratch: String::with_capacity(256),
            oracle_violation: None,
            registered_other_lower: Vec::new(),
            leaked_secret: None,
            seen_64_hex: HashSet::new(),
            seen_long_hex: HashSet::new(),
            watchers: Vec::new(),
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct Trace(Rc<RefCell<TraceInner>>);

impl Trace {
    pub(crate) fn with_mode(mode: TraceMode) -> Self {
        Self(Rc::new(RefCell::new(TraceInner::new(mode))))
    }

    /// Register a scoped live watcher that captures every subsequent trace line containing
    /// `needle`, across all `TraceMode`s (`Full`, `Short`, and `Digest`). Automatically unregisters
    /// when the returned [`TraceWatch`] is dropped.
    pub(crate) fn watch_matching(&self, needle: &'static str) -> TraceWatch {
        let lines = Rc::new(RefCell::new(Vec::new()));
        self.0
            .borrow_mut()
            .watchers
            .push((needle, Rc::downgrade(&lines)));
        TraceWatch { lines }
    }

    pub(crate) fn push_formatted(&self, args: std::fmt::Arguments<'_>) {
        let mut inner_guard = self.0.borrow_mut();
        let inner = &mut *inner_guard;
        inner.scratch.clear();
        let _ = inner.scratch.write_fmt(args);
        if let Some(hasher) = inner.hasher.as_mut() {
            hasher.update(inner.scratch.as_bytes());
            hasher.update(b"\n");
        }
        let seq = inner.total_count;
        inner.total_count = seq.saturating_add(1);
        if inner.oracle_violation.is_none()
            && inner
                .scratch
                .contains("ORACLE VIOLATION: external watchtower accepted")
        {
            inner.oracle_violation = Some(inner.scratch.clone());
        }
        if !inner.watchers.is_empty() {
            let line = inner.scratch.as_str();
            inner.watchers.retain(|(needle, weak)| {
                let Some(buf) = weak.upgrade() else {
                    return false;
                };
                if line.contains(needle) {
                    buf.borrow_mut().push(line.to_owned());
                }
                true
            });
        }
        match inner.mode {
            TraceMode::Full => {
                let line = inner.scratch.clone();
                inner.lines.push(line);
            }
            TraceMode::Short | TraceMode::Digest => {
                if inner.leaked_secret.is_none() && !inner.registered_other_lower.is_empty() {
                    let scratch = inner.scratch.as_str();
                    for (label, secret_lower) in &inner.registered_other_lower {
                        if contains_ascii_ci(scratch, secret_lower) {
                            inner.leaked_secret = Some(label.clone());
                            break;
                        }
                    }
                }
                let bytes = inner.scratch.as_bytes();
                let mut i = 0;
                while i + 64 <= bytes.len() {
                    if bytes[i].is_ascii_hexdigit() && (i == 0 || !bytes[i - 1].is_ascii_hexdigit())
                    {
                        let mut end = i;
                        while end < bytes.len() && bytes[end].is_ascii_hexdigit() {
                            end += 1;
                        }
                        let run_len = end - i;
                        if run_len == 64 {
                            if let Some(decoded) = decode_64_hex_bytes(&bytes[i..end]) {
                                inner.seen_64_hex.insert(decoded);
                            }
                        } else if run_len > 64 {
                            if let Ok(s) = std::str::from_utf8(&bytes[i..end]) {
                                inner.seen_long_hex.insert(s.to_ascii_lowercase());
                            }
                        }
                        i = end;
                    } else {
                        i += 1;
                    }
                }
                let cap = inner.mode.ring_capacity();
                let mut slot = if inner.tail.len() >= cap {
                    inner.tail.pop_front().map(|(_, s)| s).unwrap_or_default()
                } else {
                    String::with_capacity(inner.scratch.len())
                };
                slot.clear();
                slot.push_str(&inner.scratch);
                inner.tail.push_back((seq, slot));
            }
        }
    }

    pub(crate) fn oracle_violation(&self) -> Option<String> {
        self.0.borrow().oracle_violation.clone()
    }

    pub(crate) fn register_secrets(&self, secrets: &[(String, String)]) {
        let mut inner = self.0.borrow_mut();
        for (label, value) in secrets {
            if value.is_empty() {
                continue;
            }
            // Exact 64-hex secrets are checked in O(1) via `seen_64_hex` + `seen_long_hex`;
            // keep only non-64-hex secrets (e.g., Biscuit tokens) in the per-line substring list.
            if decode_64_hex_bytes(value.as_bytes()).is_none() {
                inner
                    .registered_other_lower
                    .push((label.clone(), value.to_ascii_lowercase()));
            }
        }
    }

    pub(crate) fn audit_secrets(&self, secrets_lower: &[(String, String)]) -> Option<String> {
        let inner = self.0.borrow();
        if let Some(leaked) = &inner.leaked_secret {
            return Some(leaked.clone());
        }
        match inner.mode {
            TraceMode::Full => {
                for line in &inner.lines {
                    for (label, secret_hex) in secrets_lower {
                        if contains_ascii_ci(line, secret_hex) {
                            return Some(label.clone());
                        }
                    }
                }
                None
            }
            TraceMode::Short | TraceMode::Digest => {
                for (label, secret_hex) in secrets_lower {
                    if let Some(decoded) = decode_64_hex_bytes(secret_hex.as_bytes()) {
                        if inner.seen_64_hex.contains(&decoded) {
                            return Some(label.clone());
                        }
                        if inner
                            .seen_long_hex
                            .iter()
                            .any(|long_hex| long_hex.contains(secret_hex.as_str()))
                        {
                            return Some(label.clone());
                        }
                    }
                    if inner
                        .tail
                        .iter()
                        .any(|(_, line)| contains_ascii_ci(line, secret_hex))
                    {
                        return Some(label.clone());
                    }
                }
                None
            }
        }
    }

    pub(crate) fn tail_text(&self, max_lines: usize) -> String {
        let inner = self.0.borrow();
        match inner.mode {
            TraceMode::Full => {
                if inner.lines.len() <= max_lines {
                    inner.lines.join("\n")
                } else {
                    let start = inner.lines.len() - max_lines;
                    format!(
                        "... ({start} earlier trace lines omitted) ...\n{}",
                        inner.lines[start..].join("\n")
                    )
                }
            }
            TraceMode::Short | TraceMode::Digest => {
                let len = inner.tail.len();
                let skip = len.saturating_sub(max_lines);
                let omitted = inner.total_count.saturating_sub(len - skip);
                let mut out = String::new();
                if omitted > 0 {
                    let _ = writeln!(
                        out,
                        "... ({omitted} earlier trace lines omitted; mode={}) ...",
                        inner.mode.as_str()
                    );
                }
                for (idx, (_, line)) in inner.tail.iter().skip(skip).enumerate() {
                    if idx > 0 {
                        out.push('\n');
                    }
                    out.push_str(line);
                }
                out
            }
        }
    }

    pub(crate) fn finalize_digest(&self) -> String {
        let mut inner = self.0.borrow_mut();
        if let Some(cached) = &inner.finalized_digest {
            return cached.clone();
        }
        let digest = if let Some(hasher) = inner.hasher.take() {
            let mut out = [0u8; 32];
            hasher.finalize(&mut out);
            hex::encode(out)
        } else {
            String::new()
        };
        inner.finalized_digest = Some(digest.clone());
        digest
    }

    pub(crate) fn take_lines(&self) -> Vec<String> {
        let mut inner = self.0.borrow_mut();
        match inner.mode {
            TraceMode::Full => std::mem::take(&mut inner.lines),
            TraceMode::Short | TraceMode::Digest => {
                inner.tail.drain(..).map(|(_, line)| line).collect()
            }
        }
    }
}

fn contains_ascii_ci(haystack: &str, needle_lower: &str) -> bool {
    let hb = haystack.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() || nb.len() > hb.len() {
        return false;
    }
    hb.windows(nb.len())
        .any(|w| w.iter().zip(nb).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

fn decode_64_hex_bytes(bytes: &[u8]) -> Option<[u8; 32]> {
    if bytes.len() != 64 {
        return None;
    }
    let hex_val = |b: u8| -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    };
    let mut out = [0u8; 32];
    for (idx, chunk) in bytes.chunks_exact(2).enumerate() {
        out[idx] = (hex_val(chunk[0])? << 4) | hex_val(chunk[1])?;
    }
    Some(out)
}

pub(crate) type Nodes = Rc<RefCell<Vec<Slot>>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AnnouncementSignatureEvent {
    pub peer: usize,
    pub channel_id: Hash256,
    pub peer_already_ready: bool,
    pub peer_had_received_announcement: bool,
    pub send_count_for_channel: usize,
    pub elapsed_ms: u128,
}

#[derive(Default)]
pub(crate) struct Slot {
    pub generation: u64,
    pub node: Option<Node>,
    pub settlement_observer: Option<ActorRef<WatchtowerMessage>>,
    pub connected: BTreeSet<usize>,
    pub pending_channels: BTreeSet<Hash256>,
    pub expired_pending_offers: BTreeSet<Hash256>,
    pub aborted_channels: BTreeSet<Hash256>,
    pub closed_events: Vec<(Hash256, Hash256)>,
    pub storage_failed: bool,
    pub broadcasts: Vec<BroadcastMessageWithTimestamp>,
    pub ready_channels: BTreeSet<Hash256>,
    pub received_announcement_signatures: BTreeSet<(usize, Hash256)>,
    pub sent_announcement_signatures: Vec<AnnouncementSignatureEvent>,
    /// `(logical_digest, power_loss_count)` captured on clean crash before node teardown so
    /// `Host::run` can verify cold-reopen crash-recovery equivalence right after
    /// `open_store_with_migration` (before any actor writes) without touching SQLite before boot.
    pub pre_crash_recovery_expectation: Option<(String, u64)>,
}

pub(crate) struct Node {
    pub actor: ActorRef<NetworkActorMessage>,
    pub store: Store,
    pub store_change_port: Arc<fnn::store::store_impl::StoreChangePort>,
    pub chain_actor: ActorRef<fnn::ckb::CkbChainMessage>,
    pub chain_client: fnn::ckb::tests::test_utils::MockCkbChainClient,
    pub signing_events: fnn::simulation::SigningEvents,
    pub gossip: Option<SimulatedGossipHandle>,
    pub network_graph: Arc<tokio::sync::RwLock<fnn::fiber::graph::NetworkGraph<Store>>>,
}

pub(crate) const NAMES: [&str; 10] = ["A", "B", "C", "D", "E", "F", "G", "H", "I", "J"];

pub(crate) fn record(trace: &Trace, message: impl std::fmt::Display) {
    let ms = turmoil::sim_elapsed().unwrap_or_default().as_millis();
    trace.push_formatted(format_args!("host +{ms:05}ms {message}"));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TcpFault {
    Dial,
    Read,
    Write,
    MidFrameEof,
}

#[derive(Clone, Copy)]
pub(crate) enum FrameLoss {
    After(usize),
    FundingUpdate(Hash256),
    FundingSignatures(Hash256),
    RevokeAndAck(Hash256),
}

#[derive(Clone, Copy)]
pub(crate) struct FrameDelay {
    pub after: usize,
    pub duration: Duration,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FrameKindFilter {
    Any,
    OpenChannelV2,
    AcceptChannelV2,
    TxUpdate,
    TxSignatures,
    TxCompleteV2,
    TxAbort,
    AddTlc,
    RemoveTlc,
    CommitmentSignedV2,
    RevokeAndAckV2,
    ChannelReadyV2,
    ReestablishChannelV2,
    ShutdownV2,
    ClosingSignedV2,
    AnnouncementSignatures,
    UpdateTlcInfo,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FrameMatcher {
    pub kind: FrameKindFilter,
    pub channel_id: Option<Hash256>,
}

#[allow(dead_code)]
impl FrameMatcher {
    pub fn any() -> Self {
        Self {
            kind: FrameKindFilter::Any,
            channel_id: None,
        }
    }

    pub fn kind(kind: FrameKindFilter) -> Self {
        Self {
            kind,
            channel_id: None,
        }
    }

    pub fn channel(kind: FrameKindFilter, channel_id: Hash256) -> Self {
        Self {
            kind,
            channel_id: Some(channel_id),
        }
    }

    pub fn matches(&self, message: &FiberMessage) -> bool {
        let kind_matches = match self.kind {
            FrameKindFilter::Any => true,
            FrameKindFilter::OpenChannelV2 => {
                matches!(message, FiberMessage::ChannelInitializationV2(_))
            }
            FrameKindFilter::AcceptChannelV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::AcceptChannelV2(_))
            ),
            FrameKindFilter::TxUpdate => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxUpdate(_))
            ),
            FrameKindFilter::TxSignatures => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxSignatures(_))
            ),
            FrameKindFilter::TxCompleteV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxCompleteV2(_))
            ),
            FrameKindFilter::TxAbort => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxAbort(_))
            ),
            FrameKindFilter::AddTlc => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::AddTlc(_))
            ),
            FrameKindFilter::RemoveTlc => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::RemoveTlc(_))
            ),
            FrameKindFilter::CommitmentSignedV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::CommitmentSignedV2(_))
            ),
            FrameKindFilter::RevokeAndAckV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::RevokeAndAckV2(_))
            ),
            FrameKindFilter::ChannelReadyV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::ChannelReadyV2(_))
            ),
            FrameKindFilter::ReestablishChannelV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::ReestablishChannelV2(_))
            ),
            FrameKindFilter::ShutdownV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::ShutdownV2(_))
            ),
            FrameKindFilter::ClosingSignedV2 => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::ClosingSignedV2(_))
            ),
            FrameKindFilter::AnnouncementSignatures => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::AnnouncementSignatures(
                    _
                ))
            ),
            FrameKindFilter::UpdateTlcInfo => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::UpdateTlcInfo(_))
            ),
        };
        if !kind_matches {
            return false;
        }
        let Some(expected_channel) = self.channel_id else {
            return true;
        };
        match message {
            FiberMessage::ChannelInitializationV2(open) => open.channel_id == expected_channel,
            FiberMessage::ChannelNormalOperation(channel_msg) => {
                channel_msg.get_channel_id() == expected_channel
            }
            FiberMessage::Init(_) => false,
        }
    }
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct BlackholeRule {
    pub matcher: FrameMatcher,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DuplicateRule {
    pub matcher: FrameMatcher,
    pub copies: usize,
    pub remaining: Option<usize>,
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AdversarialDelayRule {
    pub matcher: FrameMatcher,
    pub duration: Duration,
    pub out_of_order: bool,
    pub persistent: bool,
}

#[allow(dead_code, clippy::large_enum_variant)]
#[derive(Clone, Debug)]
pub(crate) enum InjectedWireAction {
    SendFrame(FiberMessage),
    SendRawFrame { declared_len: u32, payload: Vec<u8> },
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GossipLinkFault {
    DropFrame,
    Blackhole,
    DelayFrame(Duration),
    PartialFrameEof,
}

/// Maximum number of recent protocol frames retained per directed link `(from, to)`
/// for deterministic historical frame replay.
pub(crate) const FRAME_REPLAY_CAPACITY: usize = 32;

/// Bounded, deterministic FIFO ring buffer of captured protocol frame bytes for one directed link.
#[derive(Clone, Debug)]
pub(crate) struct FrameReplayBuffer {
    capacity: usize,
    frames: VecDeque<Vec<u8>>,
}

impl Default for FrameReplayBuffer {
    fn default() -> Self {
        Self::new(FRAME_REPLAY_CAPACITY)
    }
}

impl FrameReplayBuffer {
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            frames: VecDeque::with_capacity(cap),
        }
    }

    pub fn record(&mut self, frame_bytes: Vec<u8>) {
        if frame_bytes.is_empty() || frame_bytes.len() > MAX_FRAME_SIZE {
            return;
        }
        if self.frames.len() >= self.capacity {
            self.frames.pop_front();
        }
        self.frames.push_back(frame_bytes);
    }

    pub fn len(&self) -> usize {
        self.frames.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    pub fn select_frame(&self, prng: &mut crate::prng::SimPrng) -> Option<&[u8]> {
        if self.frames.is_empty() {
            return None;
        }
        let idx = prng.below_u64(self.frames.len() as u64) as usize;
        self.frames.get(idx).map(Vec::as_slice)
    }
}

#[derive(Clone, Default)]
pub(crate) struct LinkControl {
    reset: watch::Sender<()>,
    gossip_reset: watch::Sender<()>,
    paused: watch::Sender<bool>,
    fault: Rc<RefCell<Option<TcpFault>>>,
    hits: Rc<RefCell<Vec<TcpFault>>>,
    gossip_fault: Rc<Cell<Option<GossipLinkFault>>>,
    gossip_fault_hits: Rc<Cell<u64>>,
    blocked: Arc<AtomicU64>,
    frame_loss: Rc<Cell<Option<FrameLoss>>>,
    dropped_frames: Rc<Cell<u64>>,
    frame_delay: Rc<Cell<Option<FrameDelay>>>,
    delayed_frames: Rc<Cell<u64>>,
    blackhole: Rc<Cell<Option<BlackholeRule>>>,
    blackholed_frames: Rc<Cell<u64>>,
    duplicate: Rc<Cell<Option<DuplicateRule>>>,
    duplicated_frames: Rc<Cell<u64>>,
    adv_delay_rx: Rc<Cell<Option<AdversarialDelayRule>>>,
    adv_delay_tx: Rc<Cell<Option<AdversarialDelayRule>>>,
    adv_delayed_frames: Rc<Cell<u64>>,
    allow_malformed_refs: Rc<Cell<u32>>,
    pending_malformed_frames: Rc<Cell<u32>>,
    malformed_disconnects: Rc<Cell<u64>>,
    frame_capture: Rc<Cell<bool>>,
    last_captured: Rc<RefCell<Option<FiberMessage>>>,
    injected_queue: Rc<RefCell<VecDeque<InjectedWireAction>>>,
    injected_notify: watch::Sender<u64>,
    injected_sent: Rc<Cell<u64>>,
    chunk_size: Rc<Cell<Option<usize>>>,
    chunked_frames: Rc<Cell<u64>>,
    idle_timeout: watch::Sender<Option<Duration>>,
    idle_disconnects: Rc<Cell<u64>>,
    base_drop_rate_ppm: Rc<Cell<u64>>,
    base_drop_rng: Rc<Cell<u64>>,
    base_drop_hits: Rc<Cell<u64>>,
    clogged_until: watch::Sender<Option<Duration>>,
    clogged_frames: Rc<Cell<u64>>,
    clog_dropped_frames: Rc<Cell<u64>>,
    corrupt_bytes: Rc<Cell<Option<CorruptBytesRule>>>,
    corrupted_frames: Rc<Cell<u64>>,
    asymmetric_partition: Rc<Cell<bool>>,
    asymmetric_dropped_frames: Rc<Cell<u64>>,
    frame_history: Rc<RefCell<FrameReplayBuffer>>,
    replayed_frames: Rc<Cell<u64>>,
}

impl LinkControl {
    /// Enable strict one-way frame drop on this directed link (`from -> to`) while leaving
    /// the reverse direction (`to -> from`) completely open and deliverable.
    pub fn asymmetric_partition(&self) {
        self.asymmetric_partition.set(true);
    }

    /// Heal a previously enabled one-way asymmetric partition on this directed link.
    pub fn heal_asymmetric_partition(&self) {
        self.asymmetric_partition.set(false);
    }

    #[allow(dead_code)]
    pub fn is_asymmetric_partitioned(&self) -> bool {
        self.asymmetric_partition.get()
    }

    pub fn asymmetric_dropped_frames(&self) -> u64 {
        self.asymmetric_dropped_frames.get()
    }

    pub(crate) fn should_asymmetric_drop(&self) -> bool {
        if self.asymmetric_partition.get() {
            self.asymmetric_dropped_frames
                .set(self.asymmetric_dropped_frames.get().saturating_add(1));
            true
        } else {
            false
        }
    }

    /// Record an observed protocol frame's molecule bytes into this link's bounded replay ring buffer.
    pub fn record_protocol_frame(&self, bytes: &[u8]) {
        self.frame_history.borrow_mut().record(bytes.to_vec());
    }

    /// Number of historical protocol frames currently buffered for replay on this link.
    pub fn recorded_frame_count(&self) -> usize {
        self.frame_history.borrow().len()
    }

    /// Cumulative number of historical frames re-injected onto this link.
    pub fn replayed_frames(&self) -> u64 {
        self.replayed_frames.get()
    }

    /// Deterministically select a historical frame from this link's ring buffer via `prng`
    /// and enqueue it for wire re-injection (`from -> to`).
    pub fn replay_historical_frame(&self, prng: &mut crate::prng::SimPrng) -> Option<FiberMessage> {
        let selected = self
            .frame_history
            .borrow()
            .select_frame(prng)
            .map(<[u8]>::to_vec)?;
        let message = FiberMessage::from_molecule_slice(&selected).ok()?;
        self.push_wire_action(InjectedWireAction::SendFrame(message.clone()));
        self.replayed_frames
            .set(self.replayed_frames.get().saturating_add(1));
        Some(message)
    }

    pub fn set_clogged_until(&self, until: Option<Duration>) {
        self.clogged_until.send_replace(until);
    }

    pub fn clogged_frames(&self) -> u64 {
        self.clogged_frames.get()
    }

    pub fn clog_dropped_frames(&self) -> u64 {
        self.clog_dropped_frames.get()
    }

    pub fn set_corrupt_bytes(&self, rule: Option<CorruptBytesRule>) {
        self.corrupt_bytes.set(rule);
    }

    pub fn corrupted_frames(&self) -> u64 {
        self.corrupted_frames.get()
    }

    fn take_corrupt_bytes(&self) -> Option<(CorruptBytesMode, u64)> {
        let mut rule = self.corrupt_bytes.get()?;
        if rule.remaining == 0 {
            self.corrupt_bytes.set(None);
            return None;
        }
        rule.remaining -= 1;
        let out_seed = rule.seed;
        rule.seed = rule.seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.corrupt_bytes.set((rule.remaining > 0).then_some(rule));
        self.corrupted_frames
            .set(self.corrupted_frames.get().saturating_add(1));
        Some((rule.mode, out_seed))
    }
    pub fn set_base_drop_rate(&self, ppm: u64, link_seed: u64) {
        self.base_drop_rate_ppm.set(ppm);
        if ppm > 0 && self.base_drop_rng.get() == 0 {
            self.base_drop_rng.set(link_seed | 1);
        }
    }

    pub fn base_drop_hits(&self) -> u64 {
        self.base_drop_hits.get()
    }

    fn should_base_drop(&self) -> bool {
        let ppm = self.base_drop_rate_ppm.get();
        if ppm == 0 {
            return false;
        }
        let mut z = self.base_drop_rng.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.base_drop_rng.set(z);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        if z % 1_000_000 < ppm {
            self.base_drop_hits
                .set(self.base_drop_hits.get().saturating_add(1));
            true
        } else {
            false
        }
    }
    #[allow(dead_code)]
    pub fn set_gossip_fault(&self, fault: Option<GossipLinkFault>) {
        self.gossip_fault.set(fault);
    }

    #[allow(dead_code)]
    pub fn gossip_fault_hits(&self) -> u64 {
        self.gossip_fault_hits.get()
    }

    fn take_gossip_fault(&self) -> Option<GossipLinkFault> {
        let fault = match self.gossip_fault.get()? {
            GossipLinkFault::Blackhole => GossipLinkFault::Blackhole,
            _ => self.gossip_fault.take()?,
        };
        self.gossip_fault_hits
            .set(self.gossip_fault_hits.get().saturating_add(1));
        Some(fault)
    }

    pub fn reset(&self) {
        self.reset.send_modify(|_| ());
    }

    pub fn reset_gossip(&self) {
        self.gossip_reset.send_modify(|_| ());
    }

    pub fn pause_writer(&self, pause: bool) {
        self.paused.send_replace(pause);
    }

    pub fn blocked(&self) -> u64 {
        self.blocked.load(Ordering::Relaxed)
    }

    pub fn set_frame_loss(&self, rule: Option<FrameLoss>) {
        self.frame_loss.set(rule);
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames.get()
    }

    pub fn set_frame_delay(&self, rule: Option<FrameDelay>) {
        self.frame_delay.set(rule);
    }

    pub fn delayed_frames(&self) -> u64 {
        self.delayed_frames.get()
    }

    #[allow(dead_code)]
    pub fn set_blackhole(&self, rule: Option<BlackholeRule>) {
        self.blackhole.set(rule);
    }

    #[allow(dead_code)]
    pub fn blackholed_frames(&self) -> u64 {
        self.blackholed_frames.get()
    }

    #[allow(dead_code)]
    pub fn set_duplicate(&self, rule: Option<DuplicateRule>) {
        self.duplicate.set(rule);
    }

    #[allow(dead_code)]
    pub fn duplicated_frames(&self) -> u64 {
        self.duplicated_frames.get()
    }

    #[allow(dead_code)]
    pub fn set_adv_delay_rx(&self, rule: Option<AdversarialDelayRule>) {
        self.adv_delay_rx.set(rule);
    }

    #[allow(dead_code)]
    pub fn set_adv_delay_tx(&self, rule: Option<AdversarialDelayRule>) {
        self.adv_delay_tx.set(rule);
    }

    #[allow(dead_code)]
    pub fn adv_delayed_frames(&self) -> u64 {
        self.adv_delayed_frames.get()
    }

    #[allow(dead_code)]
    pub fn set_allow_malformed_disconnect(&self, allow: bool) {
        let cur = self.allow_malformed_refs.get();
        if allow {
            self.allow_malformed_refs.set(cur.saturating_add(1));
        } else {
            self.allow_malformed_refs.set(cur.saturating_sub(1));
        }
    }

    pub fn add_pending_malformed_frame(&self) {
        self.pending_malformed_frames
            .set(self.pending_malformed_frames.get().saturating_add(1));
    }

    fn consume_allow_malformed_disconnect(&self) -> bool {
        if self.allow_malformed_refs.get() > 0 {
            return true;
        }
        let pending = self.pending_malformed_frames.get();
        if pending > 0 {
            self.pending_malformed_frames.set(pending - 1);
            return true;
        }
        false
    }

    #[allow(dead_code)]
    pub fn malformed_disconnects(&self) -> u64 {
        self.malformed_disconnects.get()
    }

    /// Enable or disable capturing future inbound frames on this link.
    #[allow(dead_code)]
    pub fn set_frame_capture(&self, enabled: bool) {
        self.frame_capture.set(enabled);
    }

    #[allow(dead_code)]
    pub fn last_captured(&self) -> Option<FiberMessage> {
        self.last_captured.borrow().clone()
    }

    #[allow(dead_code)]
    pub fn push_wire_action(&self, action: InjectedWireAction) {
        self.injected_queue.borrow_mut().push_back(action);
        self.injected_notify
            .send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    #[allow(dead_code)]
    pub fn push_wire_actions(&self, actions: impl IntoIterator<Item = InjectedWireAction>) {
        let mut queue = self.injected_queue.borrow_mut();
        let before = queue.len();
        queue.extend(actions);
        if queue.len() > before {
            drop(queue);
            self.injected_notify
                .send_modify(|seq| *seq = seq.wrapping_add(1));
        }
    }

    #[allow(dead_code)]
    pub fn clear_wire_actions(&self) {
        self.injected_queue.borrow_mut().clear();
    }

    #[allow(dead_code)]
    pub fn injected_sent(&self) -> u64 {
        self.injected_sent.get()
    }

    #[allow(dead_code)]
    pub fn set_chunk_size(&self, size: Option<usize>) {
        self.chunk_size.set(size.filter(|&s| s > 0));
    }

    #[allow(dead_code)]
    pub fn chunked_frames(&self) -> u64 {
        self.chunked_frames.get()
    }

    #[allow(dead_code)]
    pub fn set_idle_timeout(&self, timeout: Option<Duration>) {
        self.idle_timeout.send_replace(timeout);
    }

    #[allow(dead_code)]
    pub fn idle_disconnects(&self) -> u64 {
        self.idle_disconnects.get()
    }

    fn pop_wire_action(&self) -> Option<InjectedWireAction> {
        self.injected_queue.borrow_mut().pop_front()
    }

    fn capture_received_frame(&self, message: &FiberMessage) {
        if self.frame_capture.get() {
            *self.last_captured.borrow_mut() = Some(message.clone());
        }
    }

    fn blackhole_received_frame(&self, message: &FiberMessage) -> bool {
        let hit = self
            .blackhole
            .get()
            .is_some_and(|rule| rule.matcher.matches(message));
        if hit {
            self.blackholed_frames.set(self.blackholed_frames.get() + 1);
        }
        hit
    }

    fn duplicate_copies(&self, message: &FiberMessage) -> usize {
        let Some(mut rule) = self.duplicate.get() else {
            return 1;
        };
        if rule.remaining == Some(0) {
            self.duplicate.set(None);
            return 1;
        }
        if !rule.matcher.matches(message) {
            return 1;
        }
        let copies = rule.copies.max(1);
        if let Some(remaining) = rule.remaining.as_mut() {
            if *remaining <= 1 {
                self.duplicate.set(None);
            } else {
                *remaining -= 1;
                self.duplicate.set(Some(rule));
            }
        }
        if copies > 1 {
            self.duplicated_frames
                .set(self.duplicated_frames.get() + (copies - 1) as u64);
        }
        copies
    }

    fn next_adv_delay(&self, message: &FiberMessage, out_of_order: bool) -> Option<Duration> {
        let slot = if out_of_order {
            &self.adv_delay_rx
        } else {
            &self.adv_delay_tx
        };
        let rule = slot.get()?;
        if rule.out_of_order != out_of_order || !rule.matcher.matches(message) {
            return None;
        }
        if !rule.persistent {
            slot.set(None);
        }
        self.adv_delayed_frames
            .set(self.adv_delayed_frames.get() + 1);
        Some(rule.duration)
    }

    fn next_frame_delay(&self) -> Option<Duration> {
        let mut rule = self.frame_delay.get()?;
        if rule.after != 0 {
            rule.after -= 1;
            self.frame_delay.set(Some(rule));
            return None;
        }
        self.frame_delay.set(None);
        self.delayed_frames.set(self.delayed_frames.get() + 1);
        Some(rule.duration)
    }

    fn drop_received_frame(&self, message: &FiberMessage) -> bool {
        let hit = match self.frame_loss.get() {
            Some(FrameLoss::After(0)) => true,
            Some(FrameLoss::After(remaining)) => {
                self.frame_loss.set(Some(FrameLoss::After(remaining - 1)));
                false
            }
            Some(FrameLoss::FundingUpdate(channel)) => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxUpdate(update))
                    if update.channel_id == channel
            ),
            Some(FrameLoss::FundingSignatures(channel)) => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxSignatures(signatures))
                    if signatures.channel_id == channel
            ),
            Some(FrameLoss::RevokeAndAck(channel)) => matches!(
                message,
                FiberMessage::ChannelNormalOperation(FiberChannelMessage::RevokeAndAckV2(ack))
                    if ack.channel_id == channel
            ),
            None => false,
        };
        if hit {
            self.frame_loss.set(None);
            self.dropped_frames.set(self.dropped_frames.get() + 1);
        }
        hit
    }

    pub fn arm(&self, fault: TcpFault) {
        self.hits.borrow_mut().clear();
        self.fault.replace(Some(fault));
    }

    pub fn disarm(&self) {
        self.fault.take();
    }

    pub fn hit(&self, fault: TcpFault) -> bool {
        self.hits.borrow().contains(&fault)
    }

    fn fail(&self, operation: TcpFault) -> io::Result<()> {
        if *self.fault.borrow() != Some(operation) {
            return Ok(());
        }
        self.fault.take();
        self.hits.borrow_mut().push(operation);
        let kind = if operation == TcpFault::Dial {
            io::ErrorKind::ConnectionRefused
        } else {
            io::ErrorKind::ConnectionReset
        };
        Err(io::Error::new(kind, format!("simulated TCP {operation:?}")))
    }
}

#[derive(Clone)]
pub(crate) struct Peer {
    pub index: usize,
    pub key: Pubkey,
    pub control: LinkControl,
}

#[derive(Clone)]
pub(crate) struct Host {
    pub index: usize,
    pub key: Privkey,
    pub peers: Vec<Peer>,
    pub entropy: [u8; 32],
    pub path: PathBuf,
    pub chain: SimulatedChain,
    pub access: SimulatedChainAccess,
    pub disk: SimulatedDisk,
    pub nodes: Nodes,
    pub trace: Trace,
    pub watchtower: Option<Tower>,
    pub funding_timeout_seconds: Option<u64>,
    pub store_channel_cache_capacity: Option<usize>,
    pub diversify_node_config: bool,
    pub fiber_overrides: Option<crate::scenario::swarm::SwarmFiberOverrides>,
    pub lsp: Option<LspHostConfig>,
    pub frozen: watch::Sender<bool>,
    pub freeze_pauses: Arc<AtomicU64>,
}

pub(crate) async fn catch_unwind_future<F: std::future::Future>(
    fut: F,
) -> std::thread::Result<F::Output> {
    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(|cx| {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fut.as_mut().poll(cx))) {
            Ok(std::task::Poll::Pending) => std::task::Poll::Pending,
            Ok(std::task::Poll::Ready(val)) => std::task::Poll::Ready(Ok(val)),
            Err(payload) => std::task::Poll::Ready(Err(payload)),
        }
    })
    .await
}

async fn guard_sqlite_panic(
    disk: SimulatedDisk,
    fut: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    match catch_unwind_future(fut).await {
        Ok(res) => res,
        Err(payload) => {
            if disk.fatal_hit().is_some() {
                // Simulated SQLite fault already latched: yield cleanly so `Host::run`
                // handles `stop_on_sqlite_fault!` without tripping Tokio's `LocalSet`
                // `UnhandledPanic::ShutdownRuntime` under `--cfg tokio_unstable`.
                return std::future::pending().await;
            }
            std::panic::resume_unwind(payload);
        }
    }
}

impl Host {
    pub async fn run(self) -> Result<()> {
        struct ClearHeldCellsOnDrop(tokio::runtime::Id);
        impl Drop for ClearHeldCellsOnDrop {
            fn drop(&mut self) {
                fnn::simulation::clear_held_cells_for_runtime_id(self.0);
            }
        }
        let _clear_held_cells = ClearHeldCellsOnDrop(tokio::runtime::Handle::current().id());
        crate::scenario::register_host_runtime(self.index);
        let mut store = open_store_with_migration(
            &self.path,
            true,
            self.store_channel_cache_capacity
                .unwrap_or(fnn::fiber::config::DEFAULT_STORE_CHANNEL_CACHE_CAPACITY),
            Box::new(|_| true),
            Box::new(|_| {}),
        )
        .map_err(|error| anyhow!(error))?;
        // RecoveryEquivalenceChecker (`ManifestChecker` analog): runs right after the real node
        // performs SQLite WAL recovery & migrations and BEFORE any actor writes a single byte.
        crate::sqlite_vfs::with_driver_inspection(|| -> Result<()> {
            fnn::simulation::verify_all_store_invariants(&store).map_err(|err| {
                anyhow!(
                    "RecoveryEquivalenceChecker: node {} root store violated invariants immediately after open: {err}",
                    NAMES[self.index]
                )
            })?;
            for ns in store.hosted_tenant_namespaces() {
                let tstore = store.namespaced(ns.clone());
                fnn::simulation::verify_all_store_invariants(&tstore).map_err(|err| {
                    anyhow!(
                        "RecoveryEquivalenceChecker: node {} tenant {ns:?} violated invariants immediately after open: {err}",
                        NAMES[self.index]
                    )
                })?;
            }
            let expected = self.nodes.borrow_mut()[self.index]
                .pre_crash_recovery_expectation
                .take();
            if let Some((expected_digest, pre_crash_power_losses)) = expected {
                if self.disk.power_loss_count() == pre_crash_power_losses
                    && self.disk.fatal_hit().is_none()
                {
                    let actual_digest = fnn::simulation::store_logical_digest(&store);
                    anyhow::ensure!(
                        actual_digest == expected_digest,
                        "RecoveryEquivalenceChecker: node {} post-open logical digest {actual_digest} != pre-crash digest {expected_digest}",
                        NAMES[self.index]
                    );
                }
            }
            Ok(())
        })?;
        let store_change_port = Arc::new(fnn::store::store_impl::StoreChangePort::default());
        {
            let port = store_change_port.clone();
            store.set_watcher(Arc::new(move |change| port.send(change)));
        }
        let mut config = FiberConfig::default();
        config.auto_accept_channel_ckb_funding_amount = Some(0);
        let selector = self.index ^ (self.entropy[0] as usize);
        if let Some(overrides) = self.fiber_overrides {
            // Preserve per-node heterogeneity around the seed's `SwarmFiberOverrides` when
            // `diversify_node_config` is enabled, keeping `tlc_min_value <= 2_000`.
            let min_val = if self.diversify_node_config && selector & 1 != 0 {
                overrides.tlc_min_value.saturating_add(250).min(2_000)
            } else {
                overrides.tlc_min_value
            };
            let expiry_delta = if self.diversify_node_config && selector & 2 != 0 {
                overrides
                    .tlc_expiry_delta_ms
                    .saturating_sub(30_000)
                    .max(60_000)
            } else {
                overrides.tlc_expiry_delta_ms
            };
            config.tlc_min_value = Some(min_val);
            config.tlc_expiry_delta = Some(expiry_delta);
            config.tlc_fee_proportional_millionths =
                Some(overrides.tlc_fee_proportional_millionths);
            if self.diversify_node_config && self.lsp.is_none() {
                let auto_announce = selector & 4 == 0;
                config.auto_announce_node = Some(auto_announce);
                if auto_announce {
                    config.set_simulation_announced_addr(
                        format!("/ip4/1.2.3.{}/tcp/8228", self.index + 1),
                        3600,
                    );
                }
            }
        } else if self.diversify_node_config {
            config.tlc_min_value = Some(if selector & 1 == 0 { 0 } else { 1_000 });
            config.tlc_expiry_delta = Some(if selector & 2 == 0 {
                fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA
            } else {
                fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA - 60_000
            });
            if self.lsp.is_none() {
                let auto_announce = selector & 4 == 0;
                config.auto_announce_node = Some(auto_announce);
                if auto_announce {
                    config.set_simulation_announced_addr(
                        format!("/ip4/1.2.3.{}/tcp/8228", self.index + 1),
                        3600,
                    );
                }
            }
        }
        if let Some(timeout) = self.funding_timeout_seconds {
            config.funding_timeout_seconds = timeout;
        }
        if self.lsp.is_some() {
            config.set_simulation_announced_addr(
                format!("/ip4/1.2.3.{}/tcp/8228", self.index + 1),
                1,
            );
        }
        let generation = {
            let mut nodes = self.nodes.borrow_mut();
            nodes[self.index].generation += 1;
            nodes[self.index].generation
        };
        let mut entropy = self.entropy;
        for (byte, generation_byte) in entropy.iter_mut().zip(generation.to_le_bytes()) {
            *byte ^= generation_byte;
        }
        let p2p_control = Arc::new(SimulatedP2pControl::default());
        let gossip_transport = Arc::new(SimulatedGossipLinkTransport::default());
        let mut runtime = self
            .chain
            .start_node(
                config.clone(),
                self.key.clone(),
                entropy,
                store.clone(),
                self.access.clone(),
                p2p_control.clone(),
                Some(gossip_transport.clone()),
            )
            .await?;
        {
            let mut nodes = self.nodes.borrow_mut();
            let slot = &mut nodes[self.index];
            slot.storage_failed = false;
            slot.node = Some(Node {
                actor: runtime.actor.clone(),
                store: store.clone(),
                store_change_port: store_change_port.clone(),
                chain_actor: runtime.chain_actor.clone(),
                chain_client: runtime.chain_client.clone(),
                signing_events: runtime.signing_events.clone(),
                gossip: runtime.gossip.clone(),
                network_graph: runtime.network_graph.clone(),
            });
        }
        record(
            &self.trace,
            format_args!("{} start {generation}", NAMES[self.index]),
        );

        let mut tasks = tokio::task::JoinSet::new();
        macro_rules! stop_on_sqlite_fault {
            ($fault:expr) => {{
                let fault = $fault;
                let disconnected = {
                    let mut nodes = self.nodes.borrow_mut();
                    let slot = &mut nodes[self.index];
                    slot.storage_failed = true;
                    std::mem::take(&mut slot.connected)
                };
                for peer in disconnected {
                    record(
                        &self.trace,
                        format_args!("{} disconnected from {}", NAMES[self.index], NAMES[peer]),
                    );
                }
                if let Some(lsp_cfg) = &self.lsp {
                    lsp_cfg.slot.replace(None);
                }
                record(
                    &self.trace,
                    format_args!("{} SQLite fault {fault:?} stopped Fiber", NAMES[self.index]),
                );
                drop(tasks);
                return std::future::pending().await;
            }};
        }
        let _lsp_runtime = if let Some(lsp_cfg) = &self.lsp {
            let lsp_runtime = match start_lsp_runtime(
                &runtime,
                config.clone(),
                self.key.clone(),
                store.clone(),
                lsp_cfg.dir.clone(),
                lsp_cfg.biscuit_seed,
                lsp_cfg.config.clone(),
            )
            .await
            {
                Ok(rt) => Rc::new(rt),
                Err(err) => {
                    if let Some(fault) = self.disk.fatal_hit() {
                        stop_on_sqlite_fault!(fault);
                    }
                    return Err(err);
                }
            };
            lsp_cfg.slot.replace(Some(LspHandle {
                actor: lsp_runtime.lsp_actor.clone(),
                admin_token: lsp_runtime.admin_token.clone(),
                _runtime: lsp_runtime.clone(),
            }));
            let rpc_runtime = lsp_runtime.clone();
            let rpc_disk = self.disk.clone();
            let guard_disk = self.disk.clone();
            tasks.spawn_local(guard_sqlite_panic(guard_disk, async move {
                serve_lsp_rpc(rpc_runtime, rpc_disk).await
            }));
            record(
                &self.trace,
                format_args!("{} LSP service started", NAMES[self.index]),
            );
            Some(lsp_runtime)
        } else {
            None
        };
        let forward = match &self.watchtower {
            Some(tower) if tower.mode == TowerMode::BuiltIn => {
                let (tower, store, chain, key, signing_events) = (
                    tower.clone(),
                    store.clone(),
                    self.chain.clone(),
                    self.key.clone(),
                    runtime.signing_events.clone(),
                );
                let guard_disk = self.disk.clone();
                tasks.spawn_local(guard_sqlite_panic(guard_disk, async move {
                    tower.run(store, chain, key, signing_events).await
                }));
                None
            }
            Some(tower) => {
                let (sender, receiver, pending, pending_removals) = tower.start_forward_queue();
                let (observer, task) = self
                    .chain
                    .start_watchtower(
                        store.clone(),
                        self.key.clone(),
                        self.access.clone(),
                        false,
                        runtime.signing_events.clone(),
                    )
                    .await?;
                self.nodes.borrow_mut()[self.index].settlement_observer = Some(observer);
                let tower = tower.clone();
                let forward_pending = pending.clone();
                let forward_removals = pending_removals.clone();
                let guard_disk = self.disk.clone();
                tasks.spawn_local(guard_sqlite_panic(guard_disk, async move {
                    tower
                        .forward(receiver, forward_pending, forward_removals)
                        .await
                }));
                let guard_disk = self.disk.clone();
                tasks.spawn_local(guard_sqlite_panic(guard_disk, async move {
                    task.await.context("settlement observer task failed")?;
                    bail!("settlement observer exited");
                }));
                Some((sender, pending, pending_removals))
            }
            None => None,
        };

        for peer in &self.peers {
            let host = self.clone();
            let actor = runtime.actor.clone();
            let conn_peer = peer.clone();
            let peer_policy = runtime.peer_policy.clone();
            let p2p_control = p2p_control.clone();
            let guard_disk = self.disk.clone();
            tasks.spawn_local(guard_sqlite_panic(guard_disk, async move {
                host.connection(&actor, conn_peer, peer_policy, p2p_control)
                    .await
            }));
            if let Some(gossip) = runtime.gossip.clone() {
                let host = self.clone();
                let gossip_peer = peer.clone();
                let gossip_transport = gossip_transport.clone();
                let guard_disk = self.disk.clone();
                tasks.spawn_local(guard_sqlite_panic(guard_disk, async move {
                    host.gossip_connection(gossip_peer, gossip, gossip_transport)
                        .await
                }));
            }
        }
        loop {
            tokio::select! {
                biased;
                result = &mut runtime.task => {
                    if let Some(fault) = self.disk.fatal_hit() {
                        stop_on_sqlite_fault!(fault);
                    }
                    result.context("Fiber actor task failed")?;
                    bail!("{} Fiber actor exited", NAMES[self.index]);
                }
                Some(result) = tasks.join_next() => {
                    if let Some(fault) = self.disk.fatal_hit() {
                        stop_on_sqlite_fault!(fault);
                    }
                    result.context("Fiber host child task failed")??;
                    bail!("{} Fiber host child task exited", NAMES[self.index]);
                }
                Some(broadcast) = runtime.broadcasts.recv() => {
                    self.nodes.borrow_mut()[self.index].broadcasts.extend(broadcast);
                }
                notification = runtime.events.recv() => {
                    if let Some(fault) = self.disk.fatal_hit() {
                        stop_on_sqlite_fault!(fault);
                    }
                    let event = notification.context("Fiber events closed")?;
                    if *self.frozen.borrow() {
                        self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                        let mut frozen_rx = self.frozen.subscribe();
                        let _ = frozen_rx.wait_for(|f| !*f).await;
                    }
                    if self.watchtower.is_some() {
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            fnn::event_handler::forward_event_to_watchtower_store(
                                &runtime.signing_events,
                                event.clone(),
                                &store,
                                fnn::fiber_types::NodeId::local(),
                                &Default::default(),
                            );
                        }));
                        if let Err(payload) = res {
                            if let Some(fault) = self.disk.fatal_hit() {
                                stop_on_sqlite_fault!(fault);
                            }
                            std::panic::resume_unwind(payload);
                        }
                    }
                    if let Some((forward, pending, pending_removals)) = &forward {
                        let is_removal = matches!(
                            event,
                            NetworkServiceEvent::ChannelClosed(..)
                                | NetworkServiceEvent::ChannelAbandon(..)
                                | NetworkServiceEvent::ChannelFundingAborted(..)
                        );
                        let is_watchtower_event = is_removal
                            || matches!(
                                event,
                                NetworkServiceEvent::RemoteTxComplete(..)
                                    | NetworkServiceEvent::RevokeAndAckReceived(..)
                                    | NetworkServiceEvent::RemoteCommitmentSigned(..)
                                    | NetworkServiceEvent::LocalCommitmentSigned(..)
                                    | NetworkServiceEvent::PreimageCreated(..)
                                    | NetworkServiceEvent::PreimageRemoved(..)
                            );
                        if is_watchtower_event {
                            pending.fetch_add(1, Ordering::Relaxed);
                            if is_removal {
                                pending_removals.fetch_add(1, Ordering::Relaxed);
                            }
                            forward.send(event.clone()).map_err(|_| {
                                anyhow!("external watchtower forwarder stopped")
                            })?;
                        }
                    }
                    match event {
                        NetworkServiceEvent::ChannelPendingToBeAccepted(peer, id) => {
                            self.nodes.borrow_mut()[self.index].pending_channels.insert(id);
                            if let Some(lsp_cfg) = &self.lsp {
                                if self.peers.iter().all(|known| known.key != peer) {
                                    let (reply, _rx) = oneshot::channel();
                                    let _ = send(
                                        &runtime.actor,
                                        NetworkActorMessage::new_command(
                                            FiberActorCommand::AcceptChannel(
                                                fnn::fiber::network::AcceptChannelCommand {
                                                    temp_channel_id: id,
                                                    funding_amount: lsp_cfg.tenant_liquidity,
                                                    shutdown_script: None,
                                                    max_tlc_value_in_flight: None,
                                                    max_tlc_number_in_flight: None,
                                                    min_tlc_value: None,
                                                    tlc_fee_proportional_millionths: Some(0),
                                                    tlc_expiry_delta: None,
                                                },
                                                reply.into(),
                                            ),
                                        ),
                                    );
                                }
                            }
                        }
                        NetworkServiceEvent::ChannelAbandon(id) => {
                            self.nodes.borrow_mut()[self.index]
                                .pending_channels
                                .remove(&id);
                        }
                        NetworkServiceEvent::PendingChannelOfferExpired(id) => {
                            let mut nodes = self.nodes.borrow_mut();
                            nodes[self.index].pending_channels.remove(&id);
                            nodes[self.index].expired_pending_offers.insert(id);
                            record(
                                &self.trace,
                                format_args!("{} pending offer expired {id}", NAMES[self.index]),
                            );
                        }
                        NetworkServiceEvent::ChannelFundingAborted(id) => {
                            self.nodes.borrow_mut()[self.index].aborted_channels.insert(id);
                            record(
                                &self.trace,
                                format_args!("{} funding aborted {id}", NAMES[self.index]),
                            );
                        }
                        NetworkServiceEvent::ChannelReady(_, id, _) => {
                            self.nodes.borrow_mut()[self.index]
                                .ready_channels
                                .insert(id);
                        }
                        NetworkServiceEvent::ChannelClosed(_, id, tx_hash) => {
                            let tx: Hash256 = tx_hash.into();
                            self.nodes.borrow_mut()[self.index]
                                .closed_events
                                .push((id, tx));
                            record(
                                &self.trace,
                                format_args!("{} channel closed {id} tx={tx}", NAMES[self.index]),
                            );
                        }
                        _ => {}
                    }
                }

            }
        }
    }

    async fn gossip_connection(
        &self,
        peer: Peer,
        gossip: SimulatedGossipHandle,
        transport: Arc<SimulatedGossipLinkTransport>,
    ) -> Result<()> {
        let port = GOSSIP_PORT + self.index.min(peer.index) as u16;
        let listener = if self.index > peer.index {
            Some(TcpListener::bind(("0.0.0.0", port)).await?)
        } else {
            None
        };
        let mut reset = peer.control.reset.subscribe();
        let mut gossip_reset = peer.control.gossip_reset.subscribe();
        loop {
            let socket = if let Some(listener) = &listener {
                listener.accept().await?.0
            } else {
                let dial = TcpStream::connect((NAMES[peer.index], port));
                match tokio::time::timeout(CONNECT_TIMEOUT, dial).await {
                    Ok(Ok(socket)) => socket,
                    _ => {
                        tokio::time::sleep(RECONNECT_DELAY).await;
                        continue;
                    }
                }
            };
            reset.borrow_and_update();
            gossip_reset.borrow_and_update();
            let outbound = listener.is_none();
            let (outbox, mut outgoing) = mpsc::unbounded_channel::<Vec<u8>>();
            let session_id = transport.register_session(outbox);
            let _ = gossip.peer_connected(peer.key, session_id.into(), outbound);
            let (mut reader, mut writer) = socket.into_split();
            let mut frozen_rd = self.frozen.subscribe();
            let mut frozen_wr = self.frozen.subscribe();
            let read_loop = async {
                loop {
                    if *frozen_rd.borrow() {
                        self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = frozen_rd.wait_for(|f| !*f).await;
                    let mut hdr = [0u8; 4];
                    if reader.read_exact(&mut hdr).await.is_err() {
                        break;
                    }
                    let len = u32::from_be_bytes(hdr) as usize;
                    if len > MAX_FRAME_SIZE {
                        break;
                    }
                    let mut payload = vec![0u8; len];
                    if reader.read_exact(&mut payload).await.is_err() {
                        break;
                    }
                    if *frozen_rd.borrow() {
                        self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = frozen_rd.wait_for(|f| !*f).await;
                    if let Ok(msg) = GossipMessage::from_molecule_slice(&payload) {
                        let _ = gossip.receive_message(peer.key, msg);
                    }
                }
            };
            let write_loop = async {
                while let Some(payload) = outgoing.recv().await {
                    if *frozen_wr.borrow() {
                        self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                    }
                    let _ = frozen_wr.wait_for(|f| !*f).await;
                    if peer.control.should_asymmetric_drop() {
                        record(
                            &self.trace,
                            format_args!(
                                "{} asymmetric-partition dropped gossip frame to {}",
                                NAMES[self.index], NAMES[peer.index]
                            ),
                        );
                        continue;
                    }
                    if peer.control.should_base_drop() {
                        record(
                            &self.trace,
                            format_args!(
                                "{} wan-drop gossip frame to {}",
                                NAMES[self.index], NAMES[peer.index]
                            ),
                        );
                        continue;
                    }
                    match peer.control.take_gossip_fault() {
                        Some(GossipLinkFault::DropFrame | GossipLinkFault::Blackhole) => {
                            record(
                                &self.trace,
                                format_args!(
                                    "{} dropped gossip frame to {}",
                                    NAMES[self.index], NAMES[peer.index]
                                ),
                            );
                            continue;
                        }
                        Some(GossipLinkFault::DelayFrame(dur)) => {
                            record(
                                &self.trace,
                                format_args!(
                                    "{} delayed gossip frame to {} {}ms",
                                    NAMES[self.index],
                                    NAMES[peer.index],
                                    dur.as_millis()
                                ),
                            );
                            tokio::time::sleep(dur).await;
                        }
                        Some(GossipLinkFault::PartialFrameEof) => {
                            let len = payload.len() as u32;
                            let _ = writer.write_all(&len.to_be_bytes()).await;
                            let half = payload.len() / 2;
                            let _ = writer.write_all(&payload[..half]).await;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} truncated gossip frame EOF to {}",
                                    NAMES[self.index], NAMES[peer.index]
                                ),
                            );
                            break;
                        }
                        None => {}
                    }
                    let len = payload.len() as u32;
                    if writer.write_all(&len.to_be_bytes()).await.is_err() {
                        break;
                    }
                    if writer.write_all(&payload).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = reset.changed() => {}
                _ = gossip_reset.changed() => {}
                _ = read_loop => {}
                _ = write_loop => {}
            }
            transport.unregister_session(session_id);
            let _ = gossip.peer_disconnected(peer.key);
            if self.disk.fatal_hit().is_some() {
                return std::future::pending().await;
            }
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }

    async fn connection(
        &self,
        actor: &ActorRef<NetworkActorMessage>,
        peer: Peer,
        peer_policy: fnn::simulation::SimulatedPeerPolicy,
        p2p_control: Arc<SimulatedP2pControl>,
    ) -> Result<()> {
        let port = PORT + self.index.min(peer.index) as u16;
        let listener = if self.index > peer.index {
            Some(TcpListener::bind(("0.0.0.0", port)).await?)
        } else {
            None
        };
        let mut reset = peer.control.reset.subscribe();
        loop {
            let socket = if let Some(listener) = &listener {
                let socket = listener.accept().await?.0;
                if peer_policy.is_banned(&peer.key) {
                    record(
                        &self.trace,
                        format_args!(
                            "{} rejected banned peer {}",
                            NAMES[self.index], NAMES[peer.index]
                        ),
                    );
                    drop(socket);
                    continue;
                }
                socket
            } else {
                if peer_policy.is_banned(&peer.key) {
                    tokio::time::sleep(RECONNECT_DELAY).await;
                    continue;
                }
                let dial = async {
                    peer.control.fail(TcpFault::Dial)?;
                    TcpStream::connect((NAMES[peer.index], port)).await
                };
                match tokio::time::timeout(CONNECT_TIMEOUT, dial).await {
                    Ok(Ok(socket)) => socket,
                    _ => {
                        tokio::time::sleep(RECONNECT_DELAY).await;
                        continue;
                    }
                }
            };
            reset.borrow_and_update();
            let outbound = listener.is_none();
            let (outbox, outgoing) = mpsc::channel(QUEUE_FRAMES);
            let session_id = p2p_control.register_session(
                outbox,
                peer.control.blocked.clone(),
                peer.control.reset.clone(),
            );
            let session = PeerSession::from_raw(session_id.value(), outbound);
            send(
                actor,
                NetworkActorMessage::new_event(PublicNetworkEvent::PeerConnected(
                    peer.key,
                    session.clone(),
                )),
            )?;
            let wire = self.wire(&peer, socket, actor, outgoing, &peer_policy);
            let result = tokio::select! {
                biased;
                _ = reset.changed() => Ok(()),
                result = wire => result,
            };
            p2p_control.unregister_session(session_id);

            if self.disk.fatal_hit().is_some() {
                return std::future::pending().await;
            }
            peer_policy.on_disconnected(&peer.key);
            if self.nodes.borrow_mut()[self.index]
                .connected
                .remove(&peer.index)
            {
                record(
                    &self.trace,
                    format_args!(
                        "{} disconnected from {}",
                        NAMES[self.index], NAMES[peer.index]
                    ),
                );
            }
            send(
                actor,
                NetworkActorMessage::new_event(PublicNetworkEvent::PeerDisconnected(
                    peer.key, session,
                )),
            )?;
            result?;
            tokio::time::sleep(RECONNECT_DELAY).await;
        }
    }

    async fn wire(
        &self,
        peer: &Peer,
        socket: TcpStream,
        actor: &ActorRef<NetworkActorMessage>,
        mut outgoing: mpsc::Receiver<PeerFrameBytes>,
        peer_policy: &fnn::simulation::SimulatedPeerPolicy,
    ) -> Result<()> {
        let (mut reader, mut writer) = socket.into_split();
        let mut frozen_rd = self.frozen.subscribe();
        let mut frozen_wr = self.frozen.subscribe();
        let read = async {
            let mut deferred = tokio::task::JoinSet::new();
            let mut idle_rx = peer.control.idle_timeout.subscribe();
            loop {
                if *frozen_rd.borrow() {
                    self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                }
                let _ = frozen_rd.wait_for(|f| !*f).await;
                let mut hdr = [0u8; 4];
                let mut hdr_pos = 0usize;
                let len = loop {
                    if hdr_pos == 4 {
                        break u32::from_be_bytes(hdr) as usize;
                    }
                    if *frozen_rd.borrow() {
                        self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                        let _ = frozen_rd.wait_for(|f| !*f).await;
                        continue;
                    }
                    let timeout_opt = *idle_rx.borrow_and_update();
                    let sleep = async {
                        if let Some(d) = timeout_opt {
                            tokio::time::sleep(d).await;
                        } else {
                            std::future::pending::<()>().await;
                        }
                    };
                    tokio::select! {
                        biased;
                        res = frozen_rd.changed() => {
                            if res.is_ok() && *frozen_rd.borrow() {
                                self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                                let _ = frozen_rd.wait_for(|f| !*f).await;
                            }
                            continue;
                        }
                        Some(result) = deferred.join_next(), if !deferred.is_empty() => {
                            result.context("deferred peer frame task failed")??;
                            continue;
                        }
                        changed = idle_rx.changed() => {
                            let _ = changed;
                            continue;
                        }
                        () = sleep => {
                            peer.control
                                .idle_disconnects
                                .set(peer.control.idle_disconnects.get() + 1);
                            record(
                                &self.trace,
                                format_args!(
                                    "{} idle keepalive timeout disconnecting {}",
                                    NAMES[self.index], NAMES[peer.index]
                                ),
                            );
                            return Ok(());
                        }
                        n = reader.read(&mut hdr[hdr_pos..]) => {
                            let n = n?;
                            if n == 0 {
                                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "peer closed").into());
                            }
                            hdr_pos += n;
                        }
                    }
                };
                if len > MAX_FRAME_SIZE {
                    peer_policy.record_invalid(&peer.key);
                    if peer.control.consume_allow_malformed_disconnect() {
                        peer.control
                            .malformed_disconnects
                            .set(peer.control.malformed_disconnects.get() + 1);
                        record(
                            &self.trace,
                            format_args!(
                                "{} disconnected {} on oversized Fiber frame len={len}",
                                NAMES[self.index], NAMES[peer.index]
                            ),
                        );
                        return Ok(());
                    }
                    bail!("oversized Fiber frame");
                }
                let mut bytes = vec![0; len];
                reader.read_exact(&mut bytes).await?;
                if *frozen_rd.borrow() {
                    self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                    let _ = frozen_rd.wait_for(|f| !*f).await;
                }
                peer.control.fail(TcpFault::Read)?;
                let message = match FiberMessage::from_molecule_slice(&bytes) {
                    Ok(message) => message,
                    Err(error) => {
                        peer_policy.record_invalid(&peer.key);
                        if peer.control.consume_allow_malformed_disconnect() {
                            peer.control
                                .malformed_disconnects
                                .set(peer.control.malformed_disconnects.get() + 1);
                            record(
                                &self.trace,
                                format_args!(
                                    "{} disconnected {} on malformed Fiber frame: {error}",
                                    NAMES[self.index], NAMES[peer.index]
                                ),
                            );
                            return Ok(());
                        }
                        return Err(error.into());
                    }
                };
                let permit = match peer_policy.admit(&peer.key, bytes.len() as u64) {
                    fnn::simulation::SimulatedPeerAdmission::Admitted(permit) => permit,
                    decision @ (fnn::simulation::SimulatedPeerAdmission::Disconnect
                    | fnn::simulation::SimulatedPeerAdmission::Ban) => {
                        peer.control
                            .malformed_disconnects
                            .set(peer.control.malformed_disconnects.get() + 1);
                        record(
                            &self.trace,
                            format_args!(
                                "{} policy {:?} disconnecting {} len={}",
                                NAMES[self.index],
                                decision,
                                NAMES[peer.index],
                                bytes.len()
                            ),
                        );
                        return Ok(());
                    }
                };
                peer.control.capture_received_frame(&message);
                let kind = frame_kind(&message);
                let mut digest = DefaultHasher::new();
                bytes.hash(&mut digest);
                let digest = digest.finish();
                if peer.control.blackhole_received_frame(&message) {
                    record(
                        &self.trace,
                        format_args!(
                            "{} blackholed peer frame from {} {kind} {digest:016x}",
                            NAMES[self.index], NAMES[peer.index]
                        ),
                    );
                    continue;
                }
                if peer.control.should_base_drop() {
                    record(
                        &self.trace,
                        format_args!(
                            "{} wan-drop reset from {} {kind} {digest:016x}",
                            NAMES[self.index], NAMES[peer.index]
                        ),
                    );
                    return Ok(());
                }
                if peer.control.drop_received_frame(&message) {
                    record(
                        &self.trace,
                        format_args!(
                            "{} dropped peer frame from {} {kind} {digest:016x}",
                            NAMES[self.index], NAMES[peer.index]
                        ),
                    );
                    continue;
                }
                if let Some(delay) = peer.control.next_adv_delay(&message, true) {
                    record(
                        &self.trace,
                        format_args!(
                            "{} deferring out-of-order peer frame from {} {kind} {}ms {digest:016x}",
                            NAMES[self.index],
                            NAMES[peer.index],
                            delay.as_millis()
                        ),
                    );
                    let actor = actor.clone();
                    let peer_key = peer.key;
                    let trace = self.trace.clone();
                    let nodes = self.nodes.clone();
                    let local_index = self.index;
                    let remote_index = peer.index;
                    let local_name = NAMES[self.index];
                    let remote_name = NAMES[peer.index];
                    let is_init = matches!(message, FiberMessage::Init(_));
                    let received_ann_channel = match &message {
                        FiberMessage::ChannelNormalOperation(
                            FiberChannelMessage::AnnouncementSignatures(ann),
                        ) => Some(ann.channel_id),
                        _ => None,
                    };
                    let mut frozen_deferred = self.frozen.subscribe();
                    let freeze_pauses_deferred = self.freeze_pauses.clone();
                    deferred.spawn_local(async move {
                        tokio::time::sleep(delay).await;
                        if *frozen_deferred.borrow() {
                            freeze_pauses_deferred.fetch_add(1, Ordering::Relaxed);
                            let _ = frozen_deferred.wait_for(|f| !*f).await;
                        }
                        record(
                            &trace,
                            format_args!(
                                "{local_name} delivering deferred peer frame from {remote_name} {kind} {digest:016x}"
                            ),
                        );
                        if is_init {
                            nodes.borrow_mut()[local_index]
                                .connected
                                .insert(remote_index);
                        }
                        if let Some(channel_id) = received_ann_channel {
                            nodes.borrow_mut()[local_index]
                                .received_announcement_signatures
                                .insert((remote_index, channel_id));
                        }
                        send(
                            &actor,
                            NetworkActorMessage::new_event(PublicNetworkEvent::FiberMessage(
                                peer_key,
                                message,
                                Some(permit),
                            )),
                        )
                    });
                    continue;
                }
                let is_init = matches!(message, FiberMessage::Init(_));
                let received_ann_channel = match &message {
                    FiberMessage::ChannelNormalOperation(
                        FiberChannelMessage::AnnouncementSignatures(ann),
                    ) => Some(ann.channel_id),
                    _ => None,
                };
                record(
                    &self.trace,
                    format_args!(
                        "{} receive from {} {kind} {digest:016x}",
                        NAMES[self.index], NAMES[peer.index]
                    ),
                );
                if let Some(channel_id) = received_ann_channel {
                    self.nodes.borrow_mut()[self.index]
                        .received_announcement_signatures
                        .insert((peer.index, channel_id));
                }
                send(
                    actor,
                    NetworkActorMessage::new_event(PublicNetworkEvent::FiberMessage(
                        peer.key,
                        message,
                        Some(permit),
                    )),
                )?;
                if is_init
                    && self.nodes.borrow_mut()[self.index]
                        .connected
                        .insert(peer.index)
                {
                    record(
                        &self.trace,
                        format_args!("{} connected to {}", NAMES[self.index], NAMES[peer.index]),
                    );
                }
            }
        };
        let write = async {
            let mut paused = peer.control.paused.subscribe();
            let mut injected = peer.control.injected_notify.subscribe();
            let mut clogged_rx = peer.control.clogged_until.subscribe();
            let mut clog_buffer: VecDeque<PeerFrameBytes> = VecDeque::new();
            loop {
                if *frozen_wr.borrow() {
                    self.freeze_pauses.fetch_add(1, Ordering::Relaxed);
                }
                let _ = frozen_wr.wait_for(|f| !*f).await;
                paused.wait_for(|paused| !paused).await?;
                injected.borrow_and_update();
                // Directed link gray stall (`clogged_until`): keep TCP alive, pause forwarding
                // while buffering outbound frames up to `CLOG_QUEUE_LIMIT` (dropping overflow),
                // and burst queued frames when unclogged. If overflow dropped any frame, reset
                // the TCP stream cleanly instead of bursting post-drop frames out-of-order.
                let mut clog_dropped_any = false;
                loop {
                    let until_opt = *clogged_rx.borrow_and_update();
                    let now = turmoil::sim_elapsed().unwrap_or_default();
                    let Some(until) = until_opt.filter(|&u| now < u) else {
                        break;
                    };
                    let remaining = until.saturating_sub(now);
                    tokio::select! {
                        biased;
                        _ = tokio::time::sleep(remaining) => {
                            break;
                        }
                        res = clogged_rx.changed() => {
                            if res.is_err() {
                                break;
                            }
                        }
                        frame = outgoing.recv() => {
                            let Some(frame) = frame else {
                                return Ok(());
                            };
                            peer.control
                                .clogged_frames
                                .set(peer.control.clogged_frames.get().saturating_add(1));
                            if clog_buffer.len() >= CLOG_QUEUE_LIMIT {
                                clog_buffer.pop_front();
                                clog_dropped_any = true;
                                peer.control
                                    .clog_dropped_frames
                                    .set(peer.control.clog_dropped_frames.get().saturating_add(1));
                                record(
                                    &self.trace,
                                    format_args!(
                                        "{} clog-overflow dropped outbound frame to {} (limit={CLOG_QUEUE_LIMIT})",
                                        NAMES[self.index], NAMES[peer.index]
                                    ),
                                );
                            }
                            clog_buffer.push_back(frame);
                        }
                    }
                }
                if clog_dropped_any {
                    clog_buffer.clear();
                    return Err(io::Error::new(
                        io::ErrorKind::ConnectionReset,
                        "simulated link-clog overflow reset",
                    )
                    .into());
                }
                if let Some(action) = peer.control.pop_wire_action() {
                    match action {
                        InjectedWireAction::SendFrame(message) => {
                            let kind = frame_kind(&message);
                            let bytes = message.to_molecule_bytes();
                            anyhow::ensure!(bytes.len() <= MAX_FRAME_SIZE, "oversized Fiber frame");
                            record(
                                &self.trace,
                                format_args!(
                                    "{} injecting peer frame to {} {kind}",
                                    NAMES[self.index], NAMES[peer.index]
                                ),
                            );
                            writer.write_u32(bytes.len() as u32).await?;
                            writer.write_all(&bytes).await?;
                        }
                        InjectedWireAction::SendRawFrame {
                            declared_len,
                            payload,
                        } => {
                            record(
                                &self.trace,
                                format_args!(
                                    "{} injecting raw frame to {} declared_len={declared_len} payload_len={}",
                                    NAMES[self.index],
                                    NAMES[peer.index],
                                    payload.len()
                                ),
                            );
                            writer.write_u32(declared_len).await?;
                            if !payload.is_empty() {
                                writer.write_all(&payload).await?;
                            }
                        }
                    }
                    peer.control
                        .injected_sent
                        .set(peer.control.injected_sent.get() + 1);
                    continue;
                }
                // Drain any gray-clog burst buffer first before awaiting new outbound frames.
                let bytes = if let Some(buffered) = clog_buffer.pop_front() {
                    buffered
                } else {
                    // Observe a newly paused writer, newly queued injected action, freeze, or clog while waiting.
                    tokio::select! {
                        biased;
                        result = paused.changed() => {
                            result?;
                            continue;
                        }
                        result = frozen_wr.changed() => {
                            result?;
                            continue;
                        }
                        result = clogged_rx.changed() => {
                            result?;
                            continue;
                        }
                        result = injected.changed() => {
                            result?;
                            continue;
                        }
                        bytes = outgoing.recv() => {
                            let Some(bytes) = bytes else {
                                return Ok(());
                            };
                            bytes
                        }
                    }
                };
                let control = &peer.control;
                let frame_delay = control.next_frame_delay();
                let decoded = FiberMessage::from_molecule_slice(&bytes)
                    .map_err(|err| anyhow!("decode outbound FiberMessage: {err}"))?;
                if !matches!(decoded, FiberMessage::Init(_)) {
                    control.record_protocol_frame(&bytes);
                }
                if control.should_asymmetric_drop() {
                    let kind = frame_kind(&decoded);
                    record(
                        &self.trace,
                        format_args!(
                            "{} asymmetric-partition dropped peer frame to {} {kind}",
                            NAMES[self.index], NAMES[peer.index]
                        ),
                    );
                    continue;
                }
                if let FiberMessage::ChannelNormalOperation(
                    FiberChannelMessage::AnnouncementSignatures(ann),
                ) = &decoded
                {
                    let channel_id = ann.channel_id;
                    let (peer_already_ready, peer_had_received_announcement) = {
                        let borrowed = self.nodes.borrow();
                        let peer_slot = &borrowed[peer.index];
                        (
                            peer_slot.ready_channels.contains(&channel_id),
                            peer_slot
                                .received_announcement_signatures
                                .contains(&(self.index, channel_id)),
                        )
                    };
                    let mut nodes = self.nodes.borrow_mut();
                    let slot = &mut nodes[self.index];
                    let send_count_for_channel = slot
                        .sent_announcement_signatures
                        .iter()
                        .filter(|ev| ev.peer == peer.index && ev.channel_id == channel_id)
                        .count()
                        + 1;
                    slot.sent_announcement_signatures
                        .push(AnnouncementSignatureEvent {
                            peer: peer.index,
                            channel_id,
                            peer_already_ready,
                            peer_had_received_announcement,
                            send_count_for_channel,
                            elapsed_ms: turmoil::sim_elapsed().unwrap_or_default().as_millis(),
                        });
                }
                let message = (frame_delay.is_some()
                    || control
                        .adv_delay_tx
                        .get()
                        .is_some_and(|rule| !rule.out_of_order)
                    || control.duplicate.get().is_some())
                .then_some(decoded);
                if let Some((message, delay)) = message.as_ref().and_then(|message| {
                    frame_delay
                        .or_else(|| control.next_adv_delay(message, false))
                        .map(|delay| (message, delay))
                }) {
                    let kind = frame_kind(message);
                    record(
                        &self.trace,
                        format_args!(
                            "{} delaying peer frame to {} {kind} {}ms",
                            NAMES[self.index],
                            NAMES[peer.index],
                            delay.as_millis()
                        ),
                    );
                    // A TCP stream cannot deliver the later frames ahead of this one.
                    tokio::time::sleep(delay).await;
                }
                peer.control.fail(TcpFault::Write)?;
                let copies = message
                    .as_ref()
                    .map_or(1, |message| control.duplicate_copies(message));
                anyhow::ensure!(bytes.len() <= MAX_FRAME_SIZE, "oversized Fiber frame");
                if let Some(message) = message.as_ref().filter(|_| copies > 1) {
                    let kind = frame_kind(message);
                    record(
                        &self.trace,
                        format_args!(
                            "{} duplicating peer frame to {} {kind} copies={copies}",
                            NAMES[self.index], NAMES[peer.index]
                        ),
                    );
                }
                for _ in 0..copies {
                    if let Some((mode, corrupt_seed)) = peer.control.take_corrupt_bytes() {
                        let mut mutated = bytes.to_vec();
                        corrupt_wire_payload(&mut mutated, mode, corrupt_seed);
                        record(
                            &self.trace,
                            format_args!(
                                "{} corrupted outbound wire frame to {} mode={mode:?} len={}",
                                NAMES[self.index],
                                NAMES[peer.index],
                                mutated.len()
                            ),
                        );
                        writer.write_u32(mutated.len() as u32).await?;
                        writer.write_all(&mutated).await?;
                        continue;
                    }
                    if *peer.control.fault.borrow() == Some(TcpFault::MidFrameEof) {
                        peer.control.fault.take();
                        peer.control.hits.borrow_mut().push(TcpFault::MidFrameEof);
                        writer.write_u32(bytes.len() as u32).await?;
                        let prefix = (bytes.len() / 2).max(1).min(bytes.len());
                        writer.write_all(&bytes[..prefix]).await?;
                        return Err(io::Error::new(
                            io::ErrorKind::ConnectionReset,
                            "simulated TCP MidFrameEof",
                        )
                        .into());
                    }
                    if let Some(chunk) = peer.control.chunk_size.get() {
                        peer.control
                            .chunked_frames
                            .set(peer.control.chunked_frames.get().saturating_add(1));
                        let mut framed = Vec::with_capacity(4 + bytes.len());
                        framed.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
                        framed.extend_from_slice(&bytes);
                        for piece in framed.chunks(chunk) {
                            writer.write_all(piece).await?;
                            tokio::task::yield_now().await;
                        }
                    } else {
                        writer.write_u32(bytes.len() as u32).await?;
                        writer.write_all(&bytes).await?;
                    }
                }
            }
        };
        let result: Result<()> = tokio::select! {
            biased;
            result = read => result,
            result = write => result,
        };
        match result {
            Err(error)
                if error.downcast_ref::<io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::BrokenPipe
                    )
                }) =>
            {
                Ok(())
            }
            result => result,
        }
    }
}

fn corrupt_wire_payload(buf: &mut [u8], mode: CorruptBytesMode, seed: u64) {
    use rand::Rng as _;
    if buf.is_empty() {
        return;
    }
    let mut prng = crate::prng::SimPrng::from_seed(seed).fork("wire_corrupt");
    match mode {
        CorruptBytesMode::BitFlip => {
            // Flip bits in the first 4 bytes (molecule union/header tag) AND a random body byte
            // so deserialization reliably rejects the corrupted frame as malformed.
            let hdr_idx = prng.random_range(0..buf.len().min(4));
            buf[hdr_idx] ^= 0xFF;
            if buf.len() > 4 {
                let body_idx = prng.random_range(4..buf.len());
                buf[body_idx] ^= 1u8 << (prng.below_u64(8) as u8);
            }
        }
        CorruptBytesMode::ZeroSlice => {
            let len = (buf.len() / 2).clamp(1, 32).min(buf.len());
            buf[..len].fill(0x00);
        }
        CorruptBytesMode::Shuffle => {
            prng.shuffle(buf);
            // Guarantee at least one header byte is invalidated even for uniform buffers.
            buf[0] = buf[0].wrapping_add(0xA5);
        }
    }
}

fn frame_kind(message: &FiberMessage) -> String {
    match message {
        FiberMessage::Init(_) => "Init".to_owned(),
        FiberMessage::ChannelInitializationV2(_) => "OpenChannelV2".to_owned(),
        FiberMessage::ChannelNormalOperation(FiberChannelMessage::AddTlc(add)) => {
            format!(
                "AddTlc channel={} TLC={} payment={} amount={}",
                add.channel_id, add.tlc_id, add.payment_hash, add.amount
            )
        }
        FiberMessage::ChannelNormalOperation(FiberChannelMessage::TxUpdate(update)) => {
            format!("TxUpdate channel={}", update.channel_id)
        }
        FiberMessage::ChannelNormalOperation(message) => message.to_string(),
    }
}

/// Enable an asymmetric one-way partition dropping all frames strictly in direction `from -> to`
/// while leaving `to -> from` completely open.
#[allow(dead_code)]
pub(crate) fn asymmetric_partition(
    links: &BTreeMap<(usize, usize), LinkControl>,
    from: usize,
    to: usize,
) -> bool {
    if let Some(control) = links.get(&(from, to)) {
        control.asymmetric_partition();
        true
    } else {
        false
    }
}

/// Heal an asymmetric one-way partition on `from -> to`, restoring bidirectional flow.
#[allow(dead_code)]
pub(crate) fn heal_asymmetric_partition(
    links: &BTreeMap<(usize, usize), LinkControl>,
    from: usize,
    to: usize,
) -> bool {
    if let Some(control) = links.get(&(from, to)) {
        control.heal_asymmetric_partition();
        true
    } else {
        false
    }
}

/// Optionally record a newly observed frame on `(from, to)` and deterministically replay a
/// historical frame from `(from, to)`'s ring buffer onto the wire.
#[allow(dead_code)]
pub(crate) fn record_and_replay_frame(
    links: &BTreeMap<(usize, usize), LinkControl>,
    from: usize,
    to: usize,
    frame_bytes: Option<&[u8]>,
    prng: &mut crate::prng::SimPrng,
) -> Option<FiberMessage> {
    let control = links.get(&(from, to))?;
    if let Some(bytes) = frame_bytes {
        control.record_protocol_frame(bytes);
    }
    control.replay_historical_frame(prng)
}

pub(crate) fn send<M: ractor::Message>(actor: &ActorRef<M>, message: M) -> Result<()> {
    actor
        .send_message(message)
        .map_err(|error| anyhow!(error.to_string()))
}
