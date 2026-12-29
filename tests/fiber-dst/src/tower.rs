use std::cell::RefCell;
use std::future;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{
    atomic::{AtomicU64, AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

use crate::chain::SimulatedChain;
use crate::chain_fault::SimulatedChainAccess;
use crate::sqlite_vfs::SimulatedDisk;
use anyhow::{bail, Context, Result};
use biscuit_auth::{macros::biscuit, Algorithm, KeyPair, PrivateKey};
use fnn::event_handler::forward_event_to_client;
use fnn::fiber::{NetworkServiceEvent, Privkey};
use fnn::rpc::biscuit::BiscuitAuth;
use fnn::rpc::middleware::BiscuitAuthMiddleware;
use fnn::rpc::watchtower::{WatchtowerRpcServer, WatchtowerRpcServerImpl};
use fnn::signing::SigningEvents;
use fnn::store::{open_store_with_migration, Store};
use fnn::watchtower::WatchtowerMessage;
use hyper::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE};
use jsonrpsee::core::client::{BatchResponse, ClientT, Error as ClientError};
use jsonrpsee::core::params::BatchRequestBuilder;
use jsonrpsee::core::traits::ToRpcParams;
use jsonrpsee::server::HttpBody;
use jsonrpsee::ws_client::RpcServiceBuilder;
use ractor::ActorRef;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;
use tower::Service;
use turmoil::net::{TcpListener, TcpStream};

use crate::host::{record, Trace, NAMES};

const RPC_PORT: u16 = 7200;
// Must exceed 4x `wan_max_latency_ms` (up to 250ms one-way) so fresh TCP connect + RPC
// round-trips do not spuriously time out on high-latency WAN profiles.
const RPC_TIMEOUT: Duration = Duration::from_millis(1500);
const MAX_RPC_FRAME: usize = 1 << 20;

#[derive(Serialize, Deserialize)]
struct TowerWireEnvelope {
    token: Option<String>,
    payload: String,
}

fn tower_biscuit_root(owner: usize) -> Result<KeyPair> {
    let mut seed = [0x57u8; 32];
    seed[0] = owner as u8;
    let privkey = PrivateKey::from_bytes(&seed, Algorithm::Ed25519)
        .map_err(|err| anyhow::anyhow!("watchtower deterministic Biscuit key: {err}"))?;
    Ok(KeyPair::from(&privkey))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TowerMode {
    BuiltIn,
    External,
}

const EXTERNAL_HOSTS: [&str; 10] = [
    "W-A", "W-B", "W-C", "W-D", "W-E", "W-F", "W-G", "W-H", "W-I", "W-J",
];
const _: () = assert!(EXTERNAL_HOSTS.len() == crate::host::NAMES.len());

/// Fault injected on external watchtower JSON-RPC transport calls.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) enum TowerRpcFault {
    DropRequest {
        method: Option<&'static str>,
        once: bool,
    },
    DropResponseAfterCommit {
        method: Option<&'static str>,
        once: bool,
    },
    DelayRequest {
        method: Option<&'static str>,
        duration: Duration,
        once: bool,
    },
    DuplicateRequest {
        method: Option<&'static str>,
        copies: usize,
        once: bool,
    },
    ConcurrentDuplicateRequest {
        method: Option<&'static str>,
        copies: usize,
        once: bool,
    },
    PartialFrameEof {
        method: Option<&'static str>,
        once: bool,
    },
    AuthRejectionProbe {
        method: Option<&'static str>,
        once: bool,
    },
}

impl TowerRpcFault {
    fn matches(&self, method: &str) -> bool {
        let filter = match self {
            Self::DropRequest { method, .. }
            | Self::DropResponseAfterCommit { method, .. }
            | Self::DelayRequest { method, .. }
            | Self::DuplicateRequest { method, .. }
            | Self::ConcurrentDuplicateRequest { method, .. }
            | Self::PartialFrameEof { method, .. }
            | Self::AuthRejectionProbe { method, .. } => *method,
        };
        filter.is_none_or(|expected| expected == method)
    }

    fn is_once(&self) -> bool {
        match self {
            Self::DropRequest { once, .. }
            | Self::DropResponseAfterCommit { once, .. }
            | Self::DelayRequest { once, .. }
            | Self::DuplicateRequest { once, .. }
            | Self::ConcurrentDuplicateRequest { once, .. }
            | Self::PartialFrameEof { once, .. }
            | Self::AuthRejectionProbe { once, .. } => *once,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct TowerRpcControl {
    fault: Arc<Mutex<Option<TowerRpcFault>>>,
    hits: Arc<AtomicU64>,
    duplicates_sent: Arc<AtomicU64>,
    responses_dropped: Arc<AtomicU64>,
    dropped_remove_watch_channel: Arc<AtomicU64>,
}

#[allow(dead_code)]
impl TowerRpcControl {
    pub fn set_fault(&self, fault: Option<TowerRpcFault>) {
        *self.fault.lock().unwrap() = fault;
    }

    pub fn has_pending_fault(&self) -> bool {
        self.fault.lock().unwrap().is_some()
    }

    pub fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    pub fn duplicates_sent(&self) -> u64 {
        self.duplicates_sent.load(Ordering::Relaxed)
    }

    pub fn responses_dropped(&self) -> u64 {
        self.responses_dropped.load(Ordering::Relaxed)
    }

    pub fn dropped_remove_watch_channel(&self) -> u64 {
        self.dropped_remove_watch_channel.load(Ordering::Relaxed)
    }

    pub fn record_dropped_remove_watch_channel(&self, count: u64) {
        if count > 0 {
            self.dropped_remove_watch_channel
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    fn take_matching_fault(&self, method: &str) -> Option<TowerRpcFault> {
        let mut slot = self.fault.lock().unwrap();
        let fault = slot.as_ref()?.clone();
        if !fault.matches(method) {
            return None;
        }
        if fault.is_once() {
            slot.take();
        }
        self.hits.fetch_add(1, Ordering::Relaxed);
        Some(fault)
    }
}

#[derive(Clone)]
pub(crate) struct Tower {
    pub mode: TowerMode,
    pub enabled: watch::Sender<bool>,
    pub actor: Rc<RefCell<Option<ActorRef<WatchtowerMessage>>>>,
    pub store: Rc<RefCell<Option<Store>>>,
    pub access: SimulatedChainAccess,
    pub rpc: TowerRpcControl,
    owner: usize,
    shared_server: Option<usize>,
    server_generation: Arc<AtomicU64>,
    preimage_failures: Arc<AtomicU64>,
    pending_forwards: Rc<RefCell<Arc<AtomicUsize>>>,
    pending_removals: Rc<RefCell<Arc<AtomicUsize>>>,
    trace: Trace,
}

impl Tower {
    pub fn new(owner: usize, mode: TowerMode, trace: Trace) -> Self {
        Self {
            mode,
            owner,
            shared_server: None,
            server_generation: Arc::new(AtomicU64::new(0)),
            preimage_failures: Default::default(),
            pending_forwards: Rc::new(RefCell::new(Arc::new(AtomicUsize::new(0)))),
            pending_removals: Rc::new(RefCell::new(Arc::new(AtomicUsize::new(0)))),
            trace,
            enabled: watch::Sender::new(false),
            actor: Default::default(),
            store: Default::default(),
            access: Default::default(),
            rpc: TowerRpcControl::default(),
        }
    }

    pub fn pending_forwards(&self) -> usize {
        self.pending_forwards.borrow().load(Ordering::Relaxed)
    }

    pub fn start_forward_queue(
        &self,
    ) -> (
        mpsc::UnboundedSender<NetworkServiceEvent>,
        mpsc::UnboundedReceiver<NetworkServiceEvent>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
    ) {
        let pending = Arc::new(AtomicUsize::new(0));
        self.pending_forwards.replace(pending.clone());
        let pending_removals = Arc::new(AtomicUsize::new(0));
        let prev_removals = self.pending_removals.replace(pending_removals.clone());
        let dropped = prev_removals.load(Ordering::Relaxed);
        if dropped > 0 {
            self.rpc.record_dropped_remove_watch_channel(dropped as u64);
        }
        let (sender, receiver) = mpsc::unbounded_channel();
        (sender, receiver, pending, pending_removals)
    }

    pub(crate) fn server_generation(&self) -> Arc<AtomicU64> {
        self.server_generation.clone()
    }

    pub(crate) fn bump_server_generation(&self) {
        self.server_generation.fetch_add(1, Ordering::Release);
    }

    pub(crate) fn use_external_server(&mut self, server: usize, server_generation: Arc<AtomicU64>) {
        self.shared_server = Some(server);
        self.server_generation = server_generation;
    }

    pub fn server_index(&self) -> usize {
        self.shared_server.unwrap_or(self.owner)
    }

    pub fn name(&self) -> &'static str {
        match self.mode {
            TowerMode::BuiltIn => NAMES[self.owner],
            TowerMode::External => EXTERNAL_HOSTS[self.shared_server.unwrap_or(self.owner)],
        }
    }

    pub fn preimage_failures(&self) -> u64 {
        self.preimage_failures.load(Ordering::Relaxed)
    }

    pub async fn run(
        &self,
        store: Store,
        chain: SimulatedChain,
        key: Privkey,
        signing_events: SigningEvents,
    ) -> Result<()> {
        self.store.replace(Some(store.clone()));
        let mut enabled = self.enabled.subscribe();
        loop {
            enabled.wait_for(|active| *active).await?;
            let (actor, mut task) = chain
                .start_watchtower(
                    store.clone(),
                    key.clone(),
                    self.access.clone(),
                    true,
                    signing_events.clone(),
                )
                .await?;
            struct ActorDropGuard {
                actor: ActorRef<WatchtowerMessage>,
                slot: Rc<RefCell<Option<ActorRef<WatchtowerMessage>>>>,
            }
            impl Drop for ActorDropGuard {
                fn drop(&mut self) {
                    self.actor.kill();
                    self.slot.take();
                }
            }
            self.actor.replace(Some(actor.clone()));
            let _actor_guard = ActorDropGuard {
                actor: actor.clone(),
                slot: self.actor.clone(),
            };
            record(
                &self.trace,
                format_args!("{} watchtower started", self.name()),
            );

            tokio::select! {
                biased;
                result = &mut task => {
                    result.context("watchtower task failed")?;
                    bail!("{} watchtower exited", self.name());
                }
                result = enabled.wait_for(|active| !*active) => { result?; }
            }
            drop(_actor_guard);
            task.await.context("watchtower task failed")?;
            record(
                &self.trace,
                format_args!("{} watchtower stopped", self.name()),
            );
        }
    }

    pub async fn run_external(
        &self,
        path: PathBuf,
        chain: SimulatedChain,
        key: Privkey,
        disk: SimulatedDisk,
    ) -> Result<()> {
        fnn::simulation::register_runtime_rng_slot(
            tokio::runtime::Handle::current().id(),
            2_000 + self.shared_server.unwrap_or(self.owner) as u64,
        );
        let store = open_store_with_migration(
            &path,
            true,
            fnn::fiber::config::DEFAULT_STORE_CHANNEL_CACHE_CAPACITY,
            Box::new(|_| true),
            Box::new(|_| {}),
        )
        .map_err(|error| anyhow::anyhow!(error))?;
        let signing_events = SigningEvents::default();
        let res = tokio::try_join!(
            self.run(store.clone(), chain, key, signing_events.clone()),
            self.serve_rpc(store, signing_events, disk.clone()),
        );
        if let Some(fault) = disk.fatal_hit() {
            self.actor.take();
            self.store.take();
            record(
                &self.trace,
                format_args!("{} SQLite fault {fault:?} stopped watchtower", self.name()),
            );
            return future::pending().await;
        }
        res?;
        Ok(())
    }

    async fn serve_rpc(
        &self,
        store: Store,
        signing_events: SigningEvents,
        disk: SimulatedDisk,
    ) -> Result<()> {
        let root = tower_biscuit_root(self.owner)?;
        let auth = Arc::new(BiscuitAuth::from_pubkey(root.public().to_string())?);
        let methods: jsonrpsee::Methods = WatchtowerRpcServerImpl::new(store)
            .with_signing_events(signing_events)
            .into_rpc()
            .into();
        let (stop_handle, _server_handle) = jsonrpsee::server::stop_channel();
        let listener = TcpListener::bind(("0.0.0.0", RPC_PORT)).await?;
        self.server_generation.fetch_add(1, Ordering::Release);
        struct GenerationDropGuard(Arc<AtomicU64>);
        impl Drop for GenerationDropGuard {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Release);
            }
        }
        let _drop_guard = GenerationDropGuard(self.server_generation.clone());
        let mut requests = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                result = listener.accept() => {
                    if disk.fatal_hit().is_some() {
                        self.server_generation.fetch_add(1, Ordering::Release);
                        drop(requests);
                        return future::pending().await;
                    }
                    let (mut socket, _) = result?;
                    let methods = methods.clone();
                    let auth = auth.clone();
                    let stop_handle = stop_handle.clone();
                    let disk = disk.clone();
                    requests.spawn_local(async move {
                        let guard_disk = disk.clone();
                        let task = async move {
                            let server_config = fnn::rpc::server::build_rpc_server_config(false);
                            let mut cached_svc = None;
                            while let Ok(len) = socket.read_u32().await {
                                let length = len as usize;
                                if disk.fatal_hit().is_some() {
                                    break;
                                }
                                let disk_ref = disk.clone();
                                // Bound the lifetime of half-open requests and lost responses while
                                // keeping idle keep-alive connections open across virtual time.
                                let step = tokio::time::timeout(RPC_TIMEOUT, async {
                                    let raw = read_message_body(&mut socket, length).await?;
                                    if disk_ref.fatal_hit().is_some() {
                                        return Ok::<_, anyhow::Error>(false);
                                    }
                                    let envelope: TowerWireEnvelope = serde_json::from_str(&raw)?;
                                    let mut req_builder = hyper::Request::builder()
                                        .method(hyper::Method::POST)
                                        .uri("/")
                                        .header(
                                            CONTENT_TYPE,
                                            HeaderValue::from_static("application/json"),
                                        );
                                    if let Some(token) = envelope.token.as_deref() {
                                        req_builder = req_builder.header(
                                            AUTHORIZATION,
                                            HeaderValue::from_str(&format!("Bearer {token}"))?,
                                        );
                                    }
                                    let req = req_builder.body(HttpBody::from(envelope.payload))?;
                                    let needs_rebuild = match cached_svc.as_ref() {
                                        Some((cached_token, _)) => *cached_token != envelope.token,
                                        None => true,
                                    };
                                    if needs_rebuild {
                                        let headers = req.headers().clone();
                                        let auth_ref = auth.clone();
                                        let rpc_middleware =
                                            RpcServiceBuilder::new().layer_fn(move |service| {
                                                BiscuitAuthMiddleware {
                                                    headers: headers.clone(),
                                                    inner: service,
                                                    auth: auth_ref.clone(),
                                                    enable_auth: true,
                                                }
                                            });
                                        let svc = jsonrpsee::server::Server::builder()
                                            .set_config(server_config.clone())
                                            .to_service_builder()
                                            .set_rpc_middleware(rpc_middleware)
                                            .build(methods.clone(), stop_handle.clone());
                                        cached_svc = Some((envelope.token, svc));
                                    }
                                    let svc = &mut cached_svc.as_mut().expect("cached rpc svc").1;
                                    let response = svc.call(req).await.map_err(|err| {
                                        anyhow::anyhow!("watchtower RPC service error: {err}")
                                    })?;
                                    if disk_ref.fatal_hit().is_some() {
                                        return Ok::<_, anyhow::Error>(false);
                                    }
                                    let mut body = response.into_body();
                                    let mut bytes = Vec::new();
                                    while let Some(frame) = std::future::poll_fn(|cx| {
                                        hyper::body::Body::poll_frame(
                                            std::pin::Pin::new(&mut body),
                                            cx,
                                        )
                                    })
                                    .await
                                    {
                                        let frame = frame.map_err(|err| {
                                            anyhow::anyhow!(
                                                "read watchtower RPC response body: {err}"
                                            )
                                        })?;
                                        if let Ok(data) = frame.into_data() {
                                            bytes.extend_from_slice(&data);
                                        }
                                    }
                                    let response_text = String::from_utf8(bytes)?;
                                    write_message(&mut socket, &response_text).await?;
                                    Ok::<_, anyhow::Error>(true)
                                })
                                .await;
                                match step {
                                    Ok(Ok(true)) => {}
                                    _ => break,
                                }
                            }
                        };
                        if let Err(payload) = crate::host::catch_unwind_future(task).await {
                            if guard_disk.fatal_hit().is_none() {
                                std::panic::resume_unwind(payload);
                            }
                        }
                    });
                }
                Some(result) = requests.join_next() => {
                    if disk.fatal_hit().is_some() {
                        self.server_generation.fetch_add(1, Ordering::Release);
                        drop(requests);
                        return future::pending().await;
                    }
                    result?;
                }
            }
        }
    }

    pub async fn forward(
        &self,
        mut events: mpsc::UnboundedReceiver<NetworkServiceEvent>,
        pending: Arc<AtomicUsize>,
        pending_removals: Arc<AtomicUsize>,
    ) -> Result<()> {
        let root = tower_biscuit_root(self.shared_server.unwrap_or(self.owner))?;
        let builder = if self.shared_server.is_some() {
            let node = fnn::fiber_types::NodeId::from_bytes(vec![self.owner as u8 + 1]).to_string();
            biscuit!(
                r#"
                    read("watchtower");
                    write("watchtower");
                    node({node});
                "#,
                node = node,
            )
        } else {
            biscuit!(
                r#"
                    read("watchtower");
                    write("watchtower");
                "#
            )
        };
        let token = fnn::simulation::build_biscuit(builder, &root)
            .map_err(|err| anyhow::anyhow!("build watchtower biscuit: {err}"))?
            .to_base64()
            .map_err(|err| anyhow::anyhow!("encode watchtower biscuit: {err}"))?;
        // Shard forwarded events deterministically across K=8 keep-alive lanes keyed by
        // channel_id / payment_hash so per-channel and per-preimage ordering stays strictly FIFO
        // while high-concurrency waves avoid head-of-line blocking on a single TCP connection.
        const FORWARD_LANES: usize = 8;
        let mut lane_txs = Vec::with_capacity(FORWARD_LANES);
        let mut workers = JoinSet::new();
        for _ in 0..FORWARD_LANES {
            let (tx, mut rx) = mpsc::unbounded_channel::<NetworkServiceEvent>();
            lane_txs.push(tx);
            let client = TowerClient {
                destination: self.name(),
                bearer_token: token.clone(),
                preimage_failures: self.preimage_failures.clone(),
                rpc: self.rpc.clone(),
                server_generation: self.server_generation.clone(),
                conn: tokio::sync::Mutex::new(None),
            };
            let pending = pending.clone();
            let pending_removals = pending_removals.clone();
            let trace = self.trace.clone();
            let owner = self.owner;
            workers.spawn_local(async move {
                while let Some(event) = rx.recv().await {
                    let is_removal = matches!(
                        event,
                        NetworkServiceEvent::ChannelClosed(..)
                            | NetworkServiceEvent::ChannelAbandon(..)
                            | NetworkServiceEvent::ChannelFundingAborted(..)
                    );
                    let mut backoff_ms = 50u64;
                    let mut attempt = 0usize;
                    let result = loop {
                        attempt += 1;
                        match forward_event_to_client(event.clone(), &client).await {
                            Ok(()) => break Ok(()),
                            Err(error) => {
                                let non_retryable = error
                                    .contains("simulated dropped watchtower RPC request")
                                    || error.contains("ORACLE VIOLATION")
                                    || error.contains("InvalidParams")
                                    || error.contains("Unauthorized")
                                    || error.contains("Forbidden")
                                    || error.contains("quota exceeded")
                                    || error.contains("invalid params")
                                    || error.contains("not authorized");
                                if non_retryable || attempt >= 12 {
                                    break Err(error);
                                }
                                tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                                backoff_ms = (backoff_ms * 2).min(500);
                            }
                        }
                    };
                    pending.fetch_sub(1, Ordering::Relaxed);
                    if is_removal {
                        pending_removals.fetch_sub(1, Ordering::Relaxed);
                    }
                    if let Err(error) = result {
                        if is_removal {
                            client.rpc.record_dropped_remove_watch_channel(1);
                        }
                        record(
                            &trace,
                            format_args!(
                                "{} failed to forward event to external watchtower: {error}",
                                NAMES[owner],
                            ),
                        );
                    }
                }
            });
        }
        while let Some(event) = events.recv().await {
            let shard = event_shard_key(&event) % FORWARD_LANES;
            let _ = lane_txs[shard].send(event);
        }
        drop(lane_txs);
        while workers.join_next().await.is_some() {}
        future::pending().await
    }
}

fn event_shard_key(event: &NetworkServiceEvent) -> usize {
    let bytes: &[u8] = match event {
        NetworkServiceEvent::RemoteTxComplete(_, channel_id, ..)
        | NetworkServiceEvent::ChannelClosed(_, channel_id, _)
        | NetworkServiceEvent::ChannelAbandon(channel_id)
        | NetworkServiceEvent::ChannelFundingAborted(channel_id)
        | NetworkServiceEvent::RevokeAndAckReceived(_, channel_id, ..)
        | NetworkServiceEvent::RemoteCommitmentSigned(_, channel_id, ..)
        | NetworkServiceEvent::LocalCommitmentSigned(channel_id, ..) => channel_id.as_ref(),
        NetworkServiceEvent::PreimageCreated(payment_hash, _)
        | NetworkServiceEvent::PreimageRemoved(payment_hash) => payment_hash.as_ref(),
        _ => &[0u8],
    };
    let mut acc = 0usize;
    for &b in bytes.iter().take(4) {
        acc = acc.wrapping_mul(31).wrapping_add(b as usize);
    }
    acc
}

/// Carry Fiber's existing JSON-RPC methods over a length-prefixed Turmoil TCP stream.
struct TowerClient {
    destination: &'static str,
    bearer_token: String,
    preimage_failures: Arc<AtomicU64>,
    rpc: TowerRpcControl,
    server_generation: Arc<AtomicU64>,
    conn: tokio::sync::Mutex<Option<(u64, TcpStream)>>,
}

impl TowerClient {
    async fn send_once(&self, envelope: &str) -> Result<String, ClientError> {
        let mut guard = self.conn.lock().await;
        let cur_gen = self.server_generation.load(Ordering::Acquire);
        if guard
            .as_ref()
            .is_some_and(|(conn_gen, _)| *conn_gen != cur_gen)
        {
            // Watchtower server restarted while this keep-alive socket was idle; discard before
            // writing so the first post-restart RPC never hits a dead socket.
            *guard = None;
        }
        if let Some((_, socket)) = guard.as_mut() {
            let write_res =
                tokio::time::timeout(RPC_TIMEOUT, write_message(socket, envelope)).await;
            match write_res {
                Ok(Ok(())) => {
                    // Request was written on the reused socket; do NOT silently replay if reading
                    // the response fails (server may have committed before crashing).
                    let read_res = tokio::time::timeout(RPC_TIMEOUT, read_message(socket)).await;
                    match read_res {
                        Ok(Ok(resp)) => return Ok(resp),
                        Ok(Err(error)) => {
                            *guard = None;
                            return Err(ClientError::Transport(Box::new(error)));
                        }
                        Err(_) => {
                            *guard = None;
                            return Err(ClientError::RequestTimeout);
                        }
                    }
                }
                Ok(Err(err))
                    if matches!(
                        err.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::UnexpectedEof
                    ) =>
                {
                    // Stale idle keep-alive socket closed before request write; reconnect once.
                    *guard = None;
                }
                Ok(Err(error)) => {
                    *guard = None;
                    return Err(ClientError::Transport(Box::new(error)));
                }
                Err(_) => {
                    *guard = None;
                    return Err(ClientError::RequestTimeout);
                }
            }
        }
        let result = tokio::time::timeout(RPC_TIMEOUT, async {
            let mut socket = TcpStream::connect((self.destination, RPC_PORT)).await?;
            let connect_gen = self.server_generation.load(Ordering::Acquire);
            write_message(&mut socket, envelope).await?;
            let resp = read_message(&mut socket).await?;
            Ok::<_, io::Error>((connect_gen, socket, resp))
        })
        .await;
        match result {
            Ok(Ok((connect_gen, socket, resp))) => {
                *guard = Some((connect_gen, socket));
                Ok(resp)
            }
            Ok(Err(error)) => Err(ClientError::Transport(Box::new(error))),
            Err(_) => Err(ClientError::RequestTimeout),
        }
    }
}

impl ClientT for TowerClient {
    async fn request<R: DeserializeOwned, Params: ToRpcParams + Send>(
        &self,
        method: &str,
        params: Params,
    ) -> Result<R, ClientError> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params.to_rpc_params()?,
        })
        .to_string();
        let envelope = serde_json::to_string(&TowerWireEnvelope {
            token: Some(self.bearer_token.clone()),
            payload: payload.clone(),
        })?;
        let fault = self.rpc.take_matching_fault(method);
        let response = match fault {
            Some(TowerRpcFault::DropRequest { .. }) => Err(ClientError::Custom(format!(
                "simulated dropped watchtower RPC request {method}"
            ))),
            Some(TowerRpcFault::DelayRequest { duration, .. }) => {
                tokio::time::sleep(duration).await;
                self.send_once(&envelope).await
            }
            Some(TowerRpcFault::DropResponseAfterCommit {
                method: fault_method,
                once,
            }) => {
                // Drop any cached socket (which may be half-closed after PartialFrameEof or
                // a watchtower restart) so the request reaches the server cleanly before we
                // simulate dropping its response after commit.
                *self.conn.lock().await = None;
                match self.send_once(&envelope).await {
                    Ok(_) => {
                        *self.conn.lock().await = None;
                        self.rpc.responses_dropped.fetch_add(1, Ordering::Relaxed);
                        Err(ClientError::RequestTimeout)
                    }
                    Err(err) => {
                        if once {
                            let mut slot = self.rpc.fault.lock().unwrap();
                            if slot.is_none() {
                                *slot = Some(TowerRpcFault::DropResponseAfterCommit {
                                    method: fault_method,
                                    once: true,
                                });
                            }
                        }
                        Err(err)
                    }
                }
            }
            Some(TowerRpcFault::DuplicateRequest { copies, .. }) => {
                let copies = copies.max(2);
                let first = self.send_once(&envelope).await;
                for _ in 1..copies {
                    self.rpc.duplicates_sent.fetch_add(1, Ordering::Relaxed);
                    let _ = self.send_once(&envelope).await;
                }
                first
            }
            Some(TowerRpcFault::ConcurrentDuplicateRequest { copies, .. }) => {
                let copies = copies.max(2);
                let mut set = JoinSet::new();
                for i in 0..copies {
                    if i > 0 {
                        self.rpc.duplicates_sent.fetch_add(1, Ordering::Relaxed);
                    }
                    let dest = self.destination;
                    let env = envelope.clone();
                    set.spawn_local(async move {
                        let result = tokio::time::timeout(RPC_TIMEOUT, async {
                            let mut socket = TcpStream::connect((dest, RPC_PORT)).await?;
                            write_message(&mut socket, &env).await?;
                            read_message(&mut socket).await
                        })
                        .await;
                        result
                            .map_err(|_| ClientError::RequestTimeout)
                            .and_then(|r| r.map_err(|e| ClientError::Transport(Box::new(e))))
                    });
                }
                let mut results = Vec::with_capacity(copies);
                while let Some(joined) = set.join_next().await {
                    if let Ok(res) = joined {
                        results.push(res);
                    }
                }
                results
                    .into_iter()
                    .find(|res| res.is_ok())
                    .unwrap_or_else(|| Err(ClientError::RequestTimeout))
            }
            Some(TowerRpcFault::PartialFrameEof { .. }) => {
                // Corrupt the lane's active keep-alive socket (or a fresh socket) with a
                // truncated length-prefixed frame and close it abruptly, then verify the server
                // stays healthy by issuing a real request on a freshly established connection.
                let truncated_socket = self.conn.lock().await.take().map(|(_, s)| s);
                let _ = tokio::time::timeout(RPC_TIMEOUT, async {
                    let socket = match truncated_socket {
                        Some(s) => Ok(s),
                        None => TcpStream::connect((self.destination, RPC_PORT)).await,
                    };
                    if let Ok(mut socket) = socket {
                        let bytes = envelope.as_bytes();
                        let _ = socket.write_u32(bytes.len() as u32).await;
                        let half = (bytes.len() / 2).max(1);
                        let _ = socket.write_all(&bytes[..half]).await;
                    }
                })
                .await;
                self.send_once(&envelope).await
            }
            Some(TowerRpcFault::AuthRejectionProbe { .. }) => {
                // Probe 1: missing bearer token must be rejected by external watchtower BiscuitAuthMiddleware.
                let missing_env = serde_json::to_string(&TowerWireEnvelope {
                    token: None,
                    payload: payload.clone(),
                })?;
                let missing_resp = self.send_once(&missing_env).await?;
                let missing_val: Value = serde_json::from_str(&missing_resp)?;
                if missing_val.get("error").is_none() {
                    return Err(ClientError::Custom(format!(
                        "ORACLE VIOLATION: external watchtower accepted missing Biscuit token: {missing_resp}"
                    )));
                }
                // Probe 2: wrong-root Biscuit token must be rejected.
                let wrong_priv = PrivateKey::from_bytes(&[0xdd; 32], Algorithm::Ed25519)
                    .map_err(|e| ClientError::Custom(e.to_string()))?;
                let wrong_root = KeyPair::from(&wrong_priv);
                let wrong_token = fnn::simulation::build_biscuit(
                    biscuit!(r#"read("watchtower"); write("watchtower");"#),
                    &wrong_root,
                )
                .map_err(|e| ClientError::Custom(e.to_string()))?
                .to_base64()
                .map_err(|e| ClientError::Custom(e.to_string()))?;
                let wrong_env = serde_json::to_string(&TowerWireEnvelope {
                    token: Some(wrong_token),
                    payload: payload.clone(),
                })?;
                let wrong_resp = self.send_once(&wrong_env).await?;
                let wrong_val: Value = serde_json::from_str(&wrong_resp)?;
                if wrong_val.get("error").is_none() {
                    return Err(ClientError::Custom(format!(
                        "ORACLE VIOLATION: external watchtower accepted wrong-root Biscuit token: {wrong_resp}"
                    )));
                }
                self.send_once(&envelope).await
            }
            None => self.send_once(&envelope).await,
        };
        if response.is_err() && method == "create_preimage" {
            self.preimage_failures.fetch_add(1, Ordering::Relaxed);
        }
        let response = response?;
        let response: Value = serde_json::from_str(&response)?;
        if let Some(error) = response.get("error") {
            return Err(ClientError::Call(serde_json::from_value(error.clone())?));
        }
        let result = response
            .get("result")
            .context("watchtower RPC response missing result")
            .map_err(|error| ClientError::Custom(error.to_string()))?;
        Ok(serde_json::from_value(result.clone())?)
    }

    async fn notification<Params: ToRpcParams + Send>(
        &self,
        _: &str,
        _: Params,
    ) -> Result<(), ClientError> {
        Err(ClientError::HttpNotImplemented)
    }

    async fn batch_request<'a, R>(
        &self,
        _: BatchRequestBuilder<'a>,
    ) -> Result<BatchResponse<'a, R>, ClientError>
    where
        R: DeserializeOwned + std::fmt::Debug + 'a,
    {
        Err(ClientError::HttpNotImplemented)
    }
}

async fn write_message(socket: &mut TcpStream, value: &str) -> io::Result<()> {
    if value.len() > MAX_RPC_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized watchtower RPC message",
        ));
    }
    socket.write_u32(value.len() as u32).await?;
    socket.write_all(value.as_bytes()).await
}

async fn read_message(socket: &mut TcpStream) -> io::Result<String> {
    let length = socket.read_u32().await? as usize;
    read_message_body(socket, length).await
}

async fn read_message_body(socket: &mut TcpStream, length: usize) -> io::Result<String> {
    if length > MAX_RPC_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized watchtower RPC message",
        ));
    }
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).await?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
