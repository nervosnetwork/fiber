use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use ckb_types::packed::{CellInput, OutPoint, Script, Transaction};
use ckb_types::prelude::*;
use fiber_json_types::{
    ChannelSigningStatus, ChannelSigningTransition, CreatePreimageParams,
    GetChannelSigningStatusParams, GetChannelSigningStatusResult, GetInvoiceParams,
    GetInvoiceResult, GetPaymentCommandParams, GetPaymentCommandResult,
    GetWatchtowerSigningStatusParams, GetWatchtowerSigningStatusResult, InvoiceParams,
    InvoiceResult, ListChannelsParams, ListChannelsResult, NewInvoiceParams,
    OpenChannelWithExternalFundingParams, OpenChannelWithExternalFundingResult,
    PaymentStatus as JsonPaymentStatus, RegisterLspTenantParams, RegisterLspTenantResult,
    SendPaymentCommandParams, SettleInvoiceParams, ShutdownChannelParams,
    SubmitChannelSignatureParams, SubmitChannelSignatureResult, SubmitSignedFundingTxParams,
    SubmitSignedFundingTxResult, SubmitWatchtowerSignatureParams, SubmitWatchtowerSignatureResult,
    WatchtowerSigningStatus,
};
use fiber_lsp_sdk::{
    ChainVerifier, ChannelKeyId, CloseAuthorization, FundingVerifier, HostedSession,
    HostedSessionState, MemoryStore, NoopWatchtowerEventHandler, OnchainSpendAuthorization,
    OpeningNetwork, OpeningPersistence, PaymentAuthorization, ProcessOutcome, RootKey, RootSigner,
    SessionError, SigningPolicy, SubmitParams, TenantOpeningRpc, VerifiedCell,
};
use fnn::fiber::config::{DEFAULT_MIN_SHUTDOWN_FEE, MILLI_SECONDS_PER_EPOCH};
use fnn::fiber::{Hash256, Privkey, Pubkey};
use fnn::lsp::{LspConfig, LspServiceMessage, TenantId};
use fnn::simulation;

use crate::chain::SimulatedChain;
use crate::lsp_runtime::SimulatedLspRuntime;
use ractor::ActorRef;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use turmoil::net::{TcpListener, TcpStream};

use crate::host::{record, Trace, NAMES};

pub(crate) const LSP_RPC_PORT: u16 = 7300;
const RPC_TIMEOUT: Duration = Duration::from_millis(2_500);
const MAX_RPC_FRAME: usize = 12 << 20;
const WALLET_POLL_INTERVAL: Duration = Duration::from_millis(25);
const WATCHTOWER_MAX_FEE: u64 = 100_000;
const MAX_OPENING_FUNDING_FEE: u64 = 100_000_000;
const MAX_REMOTE_CLOSE_FEE: u64 = 100_000;

pub(crate) const WALLET_HOSTS: [&str; 4] = ["SDK-0", "SDK-1", "SDK-2", "SDK-3"];

#[derive(Clone)]
pub(crate) struct LspHandle {
    pub actor: ActorRef<LspServiceMessage>,
    pub admin_token: String,
    pub _runtime: Rc<SimulatedLspRuntime>,
}

pub(crate) type LspSlot = Rc<RefCell<Option<LspHandle>>>;

#[derive(Clone)]
pub(crate) struct LspHostConfig {
    pub dir: PathBuf,
    pub biscuit_seed: [u8; 32],
    pub config: LspConfig,
    pub tenant_liquidity: u128,
    pub slot: LspSlot,
}

#[derive(Serialize, Deserialize)]
struct WireRpcEnvelope {
    token: Option<String>,
    payload: String,
}

pub(crate) async fn serve_lsp_rpc(
    runtime: Rc<SimulatedLspRuntime>,
    disk: crate::sqlite_vfs::SimulatedDisk,
) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", LSP_RPC_PORT)).await?;
    let mut subscribe_rx = runtime.take_subscribe_rx();
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(result) = requests.join_next() => {
                if disk.fatal_hit().is_some() {
                    drop(requests);
                    return std::future::pending().await;
                }
                result?;
            }
            Some((token, payload, reply)) = async {
                match subscribe_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let runtime = runtime.clone();
                let sub_disk = disk.clone();
                requests.spawn_local(async move {
                    let res = crate::host::catch_unwind_future(
                        runtime.subscribe_raw(token.as_deref(), &payload),
                    )
                    .await;
                    match res {
                        Ok(out) => {
                            let _ = reply.send(out);
                        }
                        Err(payload) => {
                            if sub_disk.fatal_hit().is_none() {
                                std::panic::resume_unwind(payload);
                            }
                        }
                    }
                });
            }
            result = listener.accept() => {
                if disk.fatal_hit().is_some() {
                    drop(requests);
                    return std::future::pending().await;
                }
                let (mut socket, _) = result?;
                let runtime = runtime.clone();
                let disk = disk.clone();
                requests.spawn_local(async move {
                    let guard_disk = disk.clone();
                    let fut = tokio::time::timeout(RPC_TIMEOUT * 4, async {
                        let raw = read_message(&mut socket).await?;
                        if disk.fatal_hit().is_some() {
                            return Ok::<_, anyhow::Error>(());
                        }
                        let envelope: WireRpcEnvelope = serde_json::from_str(&raw)?;
                        let response = runtime
                            .call_rpc(envelope.token.as_deref(), &envelope.payload)
                            .await?;
                        write_message(&mut socket, &response).await?;
                        Ok::<_, anyhow::Error>(())
                    });
                    if let Err(payload) = crate::host::catch_unwind_future(fut).await {
                        if guard_disk.fatal_hit().is_none() {
                            std::panic::resume_unwind(payload);
                        }
                    }
                });
            }
        }
    }
}

/// Fault injected on the Turmoil TCP JSON-RPC transport between an external SDK wallet and LSP.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) enum LspRpcFault {
    /// Send the exact same serialized JSON-RPC request frame `copies` times back-to-back.
    DuplicateRequest {
        method: Option<&'static str>,
        copies: usize,
        once: bool,
    },
    /// Send the exact same serialized JSON-RPC request frame concurrently across parallel TCP sockets.
    ConcurrentDuplicateRequest {
        method: Option<&'static str>,
        copies: usize,
        once: bool,
    },
    /// Let LSP execute and commit the request, then drop the response so the wallet times out.
    DropResponseAfterCommit {
        method: Option<&'static str>,
        once: bool,
    },
    /// Drop the outgoing request before reaching the LSP.
    DropRequest {
        method: Option<&'static str>,
        once: bool,
    },
    /// Delay the outgoing request to simulate slow mobile networks.
    DelayRequest {
        method: Option<&'static str>,
        duration: Duration,
        once: bool,
    },
}

impl LspRpcFault {
    fn matches(&self, method: &str) -> bool {
        let filter = match self {
            Self::DuplicateRequest { method, .. }
            | Self::ConcurrentDuplicateRequest { method, .. }
            | Self::DropResponseAfterCommit { method, .. }
            | Self::DropRequest { method, .. }
            | Self::DelayRequest { method, .. } => *method,
        };
        filter.is_none_or(|expected| expected == method)
    }

    fn is_once(&self) -> bool {
        match self {
            Self::DuplicateRequest { once, .. }
            | Self::ConcurrentDuplicateRequest { once, .. }
            | Self::DropResponseAfterCommit { once, .. }
            | Self::DropRequest { once, .. }
            | Self::DelayRequest { once, .. } => *once,
        }
    }
}

#[derive(Clone, Default)]
pub(crate) struct LspRpcControl {
    fault: Arc<Mutex<Option<LspRpcFault>>>,
    hits: Arc<AtomicU64>,
    duplicates_sent: Arc<AtomicU64>,
    responses_dropped: Arc<AtomicU64>,
    events: Arc<Mutex<Vec<String>>>,
}

impl LspRpcControl {
    pub fn set_fault(&self, fault: Option<LspRpcFault>) {
        *self.fault.lock().unwrap() = fault;
    }

    pub fn duplicates_sent(&self) -> u64 {
        self.duplicates_sent.load(Ordering::Relaxed)
    }

    pub fn responses_dropped(&self) -> u64 {
        self.responses_dropped.load(Ordering::Relaxed)
    }

    pub fn flush_events(&self, trace: &Trace) {
        let mut events = self.events.lock().unwrap();
        for event in events.drain(..) {
            record(trace, event);
        }
    }

    fn push_event(&self, event: String) {
        self.events.lock().unwrap().push(event);
    }

    fn take_matching_fault(&self, method: &str) -> Option<LspRpcFault> {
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
struct LspRpcClient {
    wallet_name: &'static str,
    lsp_host: &'static str,
    control: LspRpcControl,
}

impl LspRpcClient {
    async fn send_once(&self, token: Option<&str>, payload: &str) -> Result<String> {
        let envelope = serde_json::to_string(&WireRpcEnvelope {
            token: token.map(str::to_owned),
            payload: payload.to_owned(),
        })?;
        let response = tokio::time::timeout(RPC_TIMEOUT, async {
            let mut socket = TcpStream::connect((self.lsp_host, LSP_RPC_PORT)).await?;
            write_message(&mut socket, &envelope).await?;
            read_message(&mut socket).await
        })
        .await
        .map_err(|_| anyhow!("LSP RPC timeout"))??;
        Ok(response)
    }

    async fn call<R: DeserializeOwned>(
        &self,
        token: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<R> {
        let payload = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        })
        .to_string();
        let fault = self.control.take_matching_fault(method);
        let raw_response = match fault {
            Some(LspRpcFault::DropRequest { .. }) => {
                self.control
                    .push_event(format!("{} RPC dropped request {method}", self.wallet_name));
                bail!("simulated dropped RPC request {method}");
            }
            Some(LspRpcFault::DelayRequest { duration, .. }) => {
                self.control.push_event(format!(
                    "{} RPC delayed request {method} by {}ms",
                    self.wallet_name,
                    duration.as_millis()
                ));
                tokio::time::sleep(duration).await;
                self.send_once(token, &payload).await?
            }
            Some(LspRpcFault::DropResponseAfterCommit { .. }) => {
                let _committed = self.send_once(token, &payload).await?;
                self.control
                    .responses_dropped
                    .fetch_add(1, Ordering::Relaxed);
                self.control.push_event(format!(
                    "{} RPC dropped response after commit {method}",
                    self.wallet_name
                ));
                bail!("simulated dropped RPC response after commit for {method}");
            }
            Some(LspRpcFault::DuplicateRequest { copies, .. }) => {
                let copies = copies.max(2);
                let first = self.send_once(token, &payload).await?;
                for copy in 1..copies {
                    self.control.duplicates_sent.fetch_add(1, Ordering::Relaxed);
                    let dup = self.send_once(token, &payload).await;
                    let summary = match &dup {
                        Ok(body) => {
                            let val: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                            if let Some(err) = val.get("error") {
                                format!("err={}", err["message"].as_str().unwrap_or("rpc error"))
                            } else {
                                format!("ok={}", val["result"])
                            }
                        }
                        Err(err) => format!("transport_err={err}"),
                    };
                    self.control.push_event(format!(
                        "{} RPC duplicate #{copy} {method} -> {summary}",
                        self.wallet_name
                    ));
                }
                first
            }
            Some(LspRpcFault::ConcurrentDuplicateRequest { copies, .. }) => {
                let copies = copies.max(2);
                let mut set = JoinSet::new();
                for copy in 0..copies {
                    let client = self.clone();
                    let tok = token.map(str::to_owned);
                    let body = payload.clone();
                    set.spawn_local(async move {
                        (copy, client.send_once(tok.as_deref(), &body).await)
                    });
                }
                let mut results: Vec<(usize, Result<String>)> = Vec::with_capacity(copies);
                while let Some(joined) = set.join_next().await {
                    results.push(joined?);
                }
                results.sort_by_key(|(copy, _)| *copy);
                let mut primary: Option<String> = None;
                for (copy, res) in results {
                    if copy > 0 {
                        self.control.duplicates_sent.fetch_add(1, Ordering::Relaxed);
                    }
                    let summary = match &res {
                        Ok(body) => {
                            let val: Value = serde_json::from_str(body).unwrap_or(Value::Null);
                            if let Some(err) = val.get("error") {
                                ensure!(
                                    err["code"].as_i64() != Some(-32603),
                                    "concurrent duplicate {method} triggered internal server error: {body}"
                                );
                                format!("err={}", err["message"].as_str().unwrap_or("rpc error"))
                            } else {
                                if primary.is_none() {
                                    primary = Some(body.clone());
                                }
                                format!("ok={}", val["result"])
                            }
                        }
                        Err(err) => format!("transport_err={err}"),
                    };
                    if copy > 0 {
                        self.control.push_event(format!(
                            "{} RPC duplicate #{copy} {method} [concurrent] -> {summary}",
                            self.wallet_name
                        ));
                    } else if primary.is_none() {
                        primary = Some(res?);
                    }
                }
                primary.context("concurrent duplicate RPC returned no response")?
            }
            None => self.send_once(token, &payload).await?,
        };
        let value: Value = serde_json::from_str(&raw_response)
            .with_context(|| format!("decode JSON-RPC response for {method}: {raw_response}"))?;
        if let Some(error) = value.get("error") {
            bail!(
                "RPC {method} error ({}): {}",
                error["code"],
                error["message"].as_str().unwrap_or(&error.to_string())
            );
        }
        let result = value.get("result").cloned().unwrap_or(Value::Null);
        serde_json::from_value(result)
            .with_context(|| format!("deserialize RPC {method} result from {raw_response}"))
    }
}

/// One-shot fault injected at exact persistence/RPC/confirmation boundaries inside `WalletHost`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SdkSignerFault {
    /// Crash the SDK wallet immediately after `confirm()` mutates in-memory signer state,
    /// BEFORE writing `sdk_store.bin` to disk and BEFORE submitting `submit_channel_signature`.
    SkipPersistAfterConfirmCrash,
    /// Crash the SDK wallet immediately after `confirm()` persists `sdk_store.bin` to disk,
    /// BEFORE transmitting `submit_channel_signature` to the LSP.
    CrashAfterPersistBeforeSubmit,
    /// Crash the SDK wallet after persisting `sdk_store.bin` to disk, BEFORE writing
    /// `session_state.json`, exercising torn dual-file wallet crash recovery.
    CrashBetweenStoreAndSessionFile,
    /// Dismiss the next `ProcessOutcome::NeedConfirmation` without calling `confirm()`, and
    /// assert that persistent signer state is bit-for-bit unchanged (Zero-Mutation Oracle).
    DismissNextConfirmation,
    /// Tamper the next `SignatureRequired` settlement balance from the LSP before passing it to
    /// `handle_channel_status`, asserting that the SDK rejects it with zero store mutation.
    TamperNextCommitmentBalance,
}

/// Persistent refusal selector injected inside `WalletHost`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefusalTarget {
    /// Refuse every channel signing transition and watchtower external-funding request.
    All,
    /// Refuse a specific `ChannelSigningTransition` (e.g. `SendClosingSigned`, `SendCommitmentSigned`).
    Transition(ChannelSigningTransition),
    /// Skip `submit_signed_funding_tx` after opening commitments complete so funding stalls pre-submission.
    OpeningFundingSubmit,
    /// Refuse watchtower `ExternalFundingRequired` signing requests.
    WatchtowerExternalFunding,
}

/// One-shot Byzantine LSP response tamper injected before SDK validation, paired with the
/// Zero-Mutation Store Oracle asserting persistent signer state is unchanged on rejection.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LspTamperKind {
    /// Mutate `settlement.remote_amount` by signed `delta` (tx-vs-settlement hash mismatch).
    CommitmentBalance { delta: i128 },
    /// Shift `delta` shannons from local to remote AND recompute CommitmentLock args hash in the
    /// unsigned commitment transaction so `settlement_matches_commitment_tx` and total capacity
    /// checks pass, isolating the SDK's authorized-TLC balance transition check.
    ConsistentCommitmentBalance { delta: u128 },
    /// Mutate `settlement.tlcs[0].payment_amount` by signed `delta`.
    SettlementTlcAmount { delta: i128 },
    /// Mutate `settlement.tlcs[0].expiry` by signed `delta`.
    SettlementTlcExpiry { delta: i64 },
    /// Drop `settlement.tlcs[0]` from the commitment snapshot.
    DropFirstTlc,
    /// Pad `settlement.tlcs` beyond `MAX_WITNESS_TLC_COUNT` so the SDK must reject before refund scanning.
    ExcessWitnessTlcCount,
    /// Mutate `content.slot.commitment_number` by signed `delta`.
    BadCommitmentNumber { delta: i64 },
    /// Mutate watchtower `ExternalFundingRequired` payout output capacity to steal `extra_fee`.
    WatchtowerFeeDrain { extra_fee: u64 },
    /// Mutate watchtower `inputs[0].since` and `required_expiry_since` to an invalid `since`.
    WatchtowerWrongSince { since: u64 },
    /// Mutate watchtower payout output lock script to an unapproved destination.
    WatchtowerWrongDestination,
    /// Inject an unexpected extra input into the watchtower settlement transaction.
    WatchtowerExtraInput,
    /// Mutate cooperative close transaction output 0 capacity to steal funds.
    ClosingOutputTamper { drain_shannons: u64 },
    /// Mutate `open_channel_with_external_funding`'s `unsigned_funding_tx` output 0 capacity/lock.
    OpeningFundingOutputTamper,
}

/// Adversarial client-side attacks (malicious external SDK signer -> LSP Host).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClientSignerAttack {
    /// Flip bits in the returned partial signature sent back to the LSP Host; assert Host
    /// rejects the invalid signature and never advances channel state with it.
    CorruptSignature,
    /// Replay an earlier completed signing response / stale `request_id` while a new signing
    /// request is pending; assert Host rejects/ignores it and never advances channel state.
    ReplayStaleRequestId,
    /// Refuse/stall external signing during an active hosted payment/revocation window for
    /// `remaining_polls` poll ticks, verifying Host does not corrupt state or double-settle
    /// and recovers cleanly once the signer resumes.
    WithholdMidPayment { remaining_polls: u32 },
}

/// Persistent adversarial policy controlling `WalletHost` refusal, slow-signer delays,
/// Byzantine LSP response tampering, and malicious external-signer client attacks.
#[allow(dead_code)]
#[derive(Clone, Debug, Default)]
pub(crate) struct SdkAdversarialPolicy {
    pub refusal: Option<RefusalTarget>,
    pub poll_delay: Duration,
    pub sign_delay: Duration,
    pub watchtower_delay: Duration,
    pub lsp_tamper: Option<LspTamperKind>,
    pub client_attack: Option<ClientSignerAttack>,
}

/// Payload generator for concurrent TCP JSON-RPC flood attacks against the simulated LSP.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) enum RpcFloodKind {
    /// Send `total_requests` valid JSON-RPC calls to `method` with `params` (using `token` or current session token).
    ValidBurst {
        token: Option<String>,
        method: &'static str,
        params: Value,
    },
    /// Send malformed JSON-RPC payload strings inside a valid wire envelope.
    MalformedJson { raw_payload: String },
    /// Send raw TCP frames with `declared_len` prefix and `payload_len` bytes to exercise frame guards.
    OversizedFrame {
        declared_len: u32,
        payload_len: usize,
    },
    /// Send valid envelopes whose JSON-RPC body exceeds production jsonrpsee `max_request_body_size`.
    OversizedBody { body_len: usize },
    /// Send valid JSON-RPC batch arrays exceeding production jsonrpsee `MAX_BATCH_REQUESTS` (32).
    OversizedBatch { count: usize },
    /// Concurrently replay the wallet's last `lsp_register_tenant` request.
    ReplayedLastRegistration,
    /// Concurrently replay the wallet's last `submit_channel_signature` request.
    ReplayedLastChannelSig,
    /// Concurrently invoke `method` with a revoked or invalid Biscuit bearer token.
    RevokedToken {
        token: String,
        method: &'static str,
        params: Value,
    },
}

/// Configuration for a concurrent JSON-RPC flood executed from `WalletHost`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct RpcFloodSpec {
    pub concurrency: usize,
    pub total_requests: usize,
    pub kind: RpcFloodKind,
}

/// Deterministic outcome summary of an `RpcFlood` run.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct RpcFloodReport {
    pub sent: usize,
    pub ok: usize,
    pub rpc_errors: usize,
    pub transport_errors: usize,
}

pub(crate) struct WalletSlot {
    pub generation: u64,
    pub online: bool,
    pub tenant_id: Option<TenantId>,
    pub bound_channels: Vec<Hash256>,
    pub commands: Option<mpsc::UnboundedSender<WalletCommand>>,
    pub signing_policy: Rc<Cell<SigningPolicy>>,
    pub signing_paused: Rc<Cell<bool>>,
    pub sdk_fault: Rc<Cell<Option<SdkSignerFault>>>,
    #[allow(dead_code)]
    pub sdk_policy: Rc<RefCell<SdkAdversarialPolicy>>,
    pub sdk_faults_hit: u64,
    pub sdk_rejections_verified: u64,
    #[allow(dead_code)]
    pub sdk_refusals_hit: u64,
    #[allow(dead_code)]
    pub sdk_watchtower_rejections_verified: u64,
    pub sdk_confirmations_dismissed: u64,
    pub rpc: LspRpcControl,
    pub channel_sigs_applied: u64,
    pub channel_sigs_already_applied: u64,
    pub closing_sigs_applied: u64,
    pub token_refreshes: u64,
    pub watchtower_sigs_applied: u64,
    pub watchtower_sigs_already_applied: u64,
    pub watchtower_backoff_hits: u64,
    pub last_registration: Option<RegisterLspTenantParams>,
    pub last_channel_sig: Option<SubmitChannelSignatureParams>,
    pub last_watchtower_sig: Option<SubmitWatchtowerSignatureParams>,
    pub clock_skew_ms: Rc<Cell<i64>>,
    pub skip_proactive_token_refresh: Rc<Cell<bool>>,
    pub malicious_sdk_bad_sig_rejected: u64,
    pub malicious_sdk_replay_rejected: u64,
    pub malicious_sdk_withhold_handled: u64,
    pub musig2_nonce_audits: u64,
    pub musig2_nonce_ledger: crate::oracle::Musig2NonceLedger,
    pub completed_channel_sigs: BTreeMap<Hash256, Vec<SubmitChannelSignatureParams>>,
    pub fatal_nonce_reuse: Option<String>,
}

impl Default for WalletSlot {
    fn default() -> Self {
        Self {
            generation: 0,
            online: false,
            tenant_id: None,
            bound_channels: Vec::new(),
            commands: None,
            signing_policy: Rc::new(Cell::new(SigningPolicy::Auto)),
            signing_paused: Rc::new(Cell::new(false)),
            sdk_fault: Rc::new(Cell::new(None)),
            sdk_policy: Rc::new(RefCell::new(SdkAdversarialPolicy::default())),
            sdk_faults_hit: 0,
            sdk_rejections_verified: 0,
            sdk_refusals_hit: 0,
            sdk_watchtower_rejections_verified: 0,
            sdk_confirmations_dismissed: 0,
            rpc: LspRpcControl::default(),
            channel_sigs_applied: 0,
            channel_sigs_already_applied: 0,
            closing_sigs_applied: 0,
            token_refreshes: 0,
            watchtower_sigs_applied: 0,
            watchtower_sigs_already_applied: 0,
            watchtower_backoff_hits: 0,
            last_registration: None,
            last_channel_sig: None,
            last_watchtower_sig: None,
            clock_skew_ms: Rc::new(Cell::new(0)),
            skip_proactive_token_refresh: Rc::new(Cell::new(false)),
            malicious_sdk_bad_sig_rejected: 0,
            malicious_sdk_replay_rejected: 0,
            malicious_sdk_withhold_handled: 0,
            musig2_nonce_audits: 0,
            musig2_nonce_ledger: crate::oracle::Musig2NonceLedger::new(),
            completed_channel_sigs: BTreeMap::new(),
            fatal_nonce_reuse: None,
        }
    }
}

pub(crate) type Wallets = Rc<RefCell<Vec<WalletSlot>>>;

pub(crate) enum WalletCommand {
    Register {
        reply: oneshot::Sender<Result<TenantId>>,
    },
    OpenChannel {
        funding_amount: u128,
        reply: oneshot::Sender<Result<Hash256>>,
    },
    OpenUdtChannel {
        funding_amount: u128,
        udt_script: Script,
        reply: oneshot::Sender<Result<Hash256>>,
    },
    CreateHoldInvoice {
        amount: u128,
        payment_hash: Hash256,
        preimage: Hash256,
        reply: oneshot::Sender<Result<InvoiceResult>>,
    },
    SettleInvoice {
        payment_hash: Hash256,
        preimage: Hash256,
        reply: oneshot::Sender<Result<()>>,
    },
    CancelInvoice {
        payment_hash: Hash256,
        reply: oneshot::Sender<Result<GetInvoiceResult>>,
    },
    GetInvoice {
        payment_hash: Hash256,
        reply: oneshot::Sender<Result<GetInvoiceResult>>,
    },
    SendPayment {
        channel_id: Hash256,
        invoice: String,
        amount: u128,
        payment_hash: Hash256,
        use_trampoline: bool,
        reply: oneshot::Sender<Result<GetPaymentCommandResult>>,
    },
    CooperativeClose {
        channel_id: Hash256,
        fee_rate: u64,
        reply: oneshot::Sender<Result<()>>,
    },
    ListChannels {
        reply: oneshot::Sender<Result<ListChannelsResult>>,
    },
    ReplayLastRegistration {
        reply: oneshot::Sender<Result<String>>,
    },
    ReplayLastChannelSignature {
        conflicting: bool,
        reply: oneshot::Sender<Result<String>>,
    },
    #[allow(dead_code)]
    ReplayLastWatchtowerSignature {
        conflicting: bool,
        reply: oneshot::Sender<Result<String>>,
    },
    #[allow(dead_code)]
    RefreshToken {
        reply: oneshot::Sender<Result<TenantId>>,
    },
    CreateWatchPreimage {
        payment_hash: Hash256,
        preimage: Hash256,
        reply: oneshot::Sender<Result<()>>,
    },
    SetSigningPolicy {
        policy: SigningPolicy,
        reply: oneshot::Sender<Result<()>>,
    },
    #[allow(dead_code)]
    CurrentToken {
        reply: oneshot::Sender<Result<Option<String>>>,
    },
    #[allow(dead_code)]
    RpcFlood {
        spec: RpcFloodSpec,
        reply: oneshot::Sender<Result<RpcFloodReport>>,
    },
    #[allow(dead_code)]
    AdminRpc {
        method: &'static str,
        params: Value,
        reply: oneshot::Sender<Result<Value>>,
    },
    #[allow(dead_code)]
    RawRpc {
        bearer_token: Option<String>,
        raw_payload: String,
        reply: oneshot::Sender<Result<String>>,
    },
    #[allow(dead_code)]
    ExerciseSdkRecoveryApis {
        channel_id: Hash256,
        reply: oneshot::Sender<Result<()>>,
    },
}

struct SimChainVerifier {
    chain: SimulatedChain,
}

#[async_trait::async_trait]
impl ChainVerifier for SimChainVerifier {
    async fn live_cell(
        &self,
        outpoint: &OutPoint,
    ) -> Result<VerifiedCell, fiber_lsp_sdk::SignerError> {
        let (output, data) = self
            .chain
            .live_cell(outpoint)
            .ok_or_else(|| fiber_lsp_sdk::SignerError::InvalidContent("cell is not live".into()))?;
        Ok(VerifiedCell { output, data })
    }

    async fn verify_commitment_lineage(
        &self,
        source: Hash256,
        outpoint: &OutPoint,
    ) -> Result<(), fiber_lsp_sdk::SignerError> {
        self.chain
            .verify_commitment_lineage(source, outpoint)
            .map_err(fiber_lsp_sdk::SignerError::InvalidContent)
    }

    async fn verify_maturity(
        &self,
        inputs: &[CellInput],
    ) -> Result<(), fiber_lsp_sdk::SignerError> {
        self.chain
            .verify_inputs_maturity(inputs)
            .map_err(|err| fiber_lsp_sdk::SignerError::InvalidContent(err.to_string()))
    }

    async fn median_time_ms(&self) -> Result<u64, fiber_lsp_sdk::SignerError> {
        Ok(crate::scenario::unskewed_virtual_time_ms())
    }
}

struct SimOpeningAdapter<'a> {
    chain: &'a SimulatedChain,
    wallet_lock: &'a Script,
    rpc: &'a LspRpcClient,
    session_file: &'a Path,
    store: &'a MemoryStore,
    store_file: &'a Path,
    pending_outbound: &'a BTreeMap<Hash256, Hash256>,
    local_initiated_close: &'a BTreeMap<Hash256, u64>,
    tamper_opening_output: std::sync::atomic::AtomicBool,
    opening_tamper_applied: std::sync::atomic::AtomicBool,
}

#[async_trait::async_trait]
impl TenantOpeningRpc for SimOpeningAdapter<'_> {
    async fn open_channel_with_external_funding(
        &self,
        token: &str,
        request: OpenChannelWithExternalFundingParams,
    ) -> Result<OpenChannelWithExternalFundingResult, SessionError> {
        let mut result: OpenChannelWithExternalFundingResult = self
            .rpc
            .call(
                Some(token),
                "open_channel_with_external_funding",
                json!([request]),
            )
            .await
            .map_err(|err| SessionError::Invalid(err.to_string()))?;
        if self
            .tamper_opening_output
            .swap(false, std::sync::atomic::Ordering::SeqCst)
        {
            let tx: Transaction = result.unsigned_funding_tx.clone().into();
            let mut outputs: Vec<_> = tx.raw().outputs().into_iter().collect();
            if let Some(first) = outputs.first_mut() {
                let cap: u64 = first.capacity().unpack();
                *first = first
                    .clone()
                    .as_builder()
                    .capacity(cap.saturating_sub(100_000_000))
                    .build();
                result.unsigned_funding_tx = tx
                    .into_view()
                    .as_advanced_builder()
                    .set_outputs(outputs)
                    .build()
                    .data()
                    .into();
                self.opening_tamper_applied
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        Ok(result)
    }
}

#[async_trait::async_trait]
impl FundingVerifier for SimOpeningAdapter<'_> {
    async fn verify_funding(
        &self,
        request: &OpenChannelWithExternalFundingParams,
        result: &OpenChannelWithExternalFundingResult,
    ) -> Result<Vec<OutPoint>, SessionError> {
        let tx: Transaction = result.unsigned_funding_tx.clone().into();
        let outputs: Vec<_> = tx.raw().outputs().into_iter().collect();
        if outputs.is_empty() {
            return Err(SessionError::Invalid(
                "unsigned funding transaction has no outputs".into(),
            ));
        }
        let funding_cap: u64 = outputs[0].capacity().unpack();
        if request.funding_udt_type_script.is_none()
            && u128::from(funding_cap) < request.funding_amount
        {
            return Err(SessionError::Invalid(format!(
                "funding output capacity {funding_cap} below requested funding_amount {}",
                request.funding_amount
            )));
        }
        let mut sdk_change_outputs = 0u128;
        for change in &outputs[1..] {
            if change.lock() == *self.wallet_lock {
                sdk_change_outputs = sdk_change_outputs
                    .saturating_add(u128::from(Unpack::<u64>::unpack(&change.capacity())));
            }
        }

        let mut seen = BTreeSet::new();
        let mut verified_inputs = Vec::with_capacity(result.unsigned_funding_tx.inputs.len());
        let mut sdk_inputs = 0u128;
        for input in &result.unsigned_funding_tx.inputs {
            let outpoint: OutPoint = input.previous_output.clone().into();
            if !seen.insert(outpoint.as_bytes().to_vec()) {
                return Err(SessionError::Invalid(
                    "duplicate input outpoint in unsigned funding transaction".into(),
                ));
            }
            let (cell, _) = self.chain.live_cell(&outpoint).ok_or_else(|| {
                SessionError::Invalid(format!("funding input {outpoint:?} is not live on chain"))
            })?;
            if cell.lock() == *self.wallet_lock {
                sdk_inputs =
                    sdk_inputs.saturating_add(u128::from(Unpack::<u64>::unpack(&cell.capacity())));
            }
            verified_inputs.push(outpoint);
        }
        if !verified_inputs.is_empty() && request.funding_udt_type_script.is_none() {
            let sdk_spent = sdk_inputs.checked_sub(sdk_change_outputs).ok_or_else(|| {
                SessionError::Invalid("funding change exceeds wallet inputs".into())
            })?;
            let fee = sdk_spent
                .checked_sub(request.funding_amount)
                .ok_or_else(|| {
                    SessionError::Invalid("wallet inputs do not cover funding amount".into())
                })?;
            if fee > u128::from(MAX_OPENING_FUNDING_FEE) {
                return Err(SessionError::Invalid(format!(
                    "funding fee {fee} exceeds budget {MAX_OPENING_FUNDING_FEE}"
                )));
            }
        }
        Ok(verified_inputs)
    }
}

#[async_trait::async_trait]
impl OpeningPersistence for SimOpeningAdapter<'_> {
    async fn save_session(&self, state: &HostedSessionState) -> Result<(), SessionError> {
        persist_wallet_files(
            self.store,
            self.store_file,
            state,
            self.pending_outbound,
            self.local_initiated_close,
            self.session_file,
        )
        .map_err(|err| SessionError::Invalid(err.to_string()))
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
struct PersistedWalletSession {
    tenant_token: Option<String>,
    token_expires_at_ms: Option<u64>,
    bindings: BTreeMap<String, String>,
    pending: Option<String>,
    opening_request: Option<Vec<u8>>,
    #[serde(default)]
    pending_outbound: BTreeMap<String, String>,
    #[serde(default)]
    local_initiated_close: BTreeMap<String, u64>,
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(tmp, path)?;
    Ok(())
}

fn persist_store_only(store: &MemoryStore, store_file: &Path) -> Result<()> {
    let snapshot = store
        .snapshot()
        .map_err(|err| anyhow!("snapshot SDK MemoryStore: {err}"))?;
    atomic_write(store_file, &snapshot)?;
    Ok(())
}

fn persist_wallet_files(
    store: &MemoryStore,
    store_file: &Path,
    state: &HostedSessionState,
    pending_outbound: &BTreeMap<Hash256, Hash256>,
    local_initiated_close: &BTreeMap<Hash256, u64>,
    session_file: &Path,
) -> Result<()> {
    persist_store_only(store, store_file)?;
    let persisted = PersistedWalletSession {
        tenant_token: state.tenant_token.clone(),
        token_expires_at_ms: state.token_expires_at_ms,
        bindings: state
            .bindings
            .iter()
            .map(|(channel, key)| (format!("{channel:#x}"), format!("{:#x}", key.0)))
            .collect(),
        pending: state.pending.map(|key| format!("{:#x}", key.0)),
        opening_request: state.opening_request.clone(),
        pending_outbound: pending_outbound
            .iter()
            .map(|(payment_hash, channel_id)| {
                (format!("{payment_hash:#x}"), format!("{channel_id:#x}"))
            })
            .collect(),
        local_initiated_close: local_initiated_close
            .iter()
            .map(|(channel_id, fee_rate)| (format!("{channel_id:#x}"), *fee_rate))
            .collect(),
    };
    atomic_write(session_file, &serde_json::to_vec(&persisted)?)?;
    Ok(())
}

fn parse_hex_hash(value: &str) -> Result<Hash256> {
    let bytes = hex::decode(value.trim_start_matches("0x"))?;
    let array: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("expected 32-byte hash"))?;
    Ok(Hash256::from(array))
}

#[allow(clippy::type_complexity)]
fn load_wallet_files(
    store_file: &Path,
    session_file: &Path,
) -> Result<(
    MemoryStore,
    HostedSessionState,
    BTreeMap<Hash256, Hash256>,
    BTreeMap<Hash256, u64>,
    bool,
)> {
    let existed = store_file.exists();
    let store = if existed {
        let bytes = std::fs::read(store_file)?;
        MemoryStore::from_snapshot(&bytes)
            .map_err(|err| anyhow!("restore SDK MemoryStore: {err}"))?
    } else {
        MemoryStore::default()
    };
    let mut pending_outbound = BTreeMap::new();
    let mut local_initiated_close = BTreeMap::new();
    let state = if session_file.exists() {
        let persisted: PersistedWalletSession =
            serde_json::from_slice(&std::fs::read(session_file)?)?;
        let mut bindings = fnn::fiber::collections::HashMap::default();
        for (channel, key) in persisted.bindings {
            bindings.insert(
                parse_hex_hash(&channel)?,
                ChannelKeyId(parse_hex_hash(&key)?),
            );
        }
        for (payment_hash, channel_id) in persisted.pending_outbound {
            pending_outbound.insert(parse_hex_hash(&payment_hash)?, parse_hex_hash(&channel_id)?);
        }
        for (channel_id, fee_rate) in persisted.local_initiated_close {
            local_initiated_close.insert(parse_hex_hash(&channel_id)?, fee_rate);
        }
        HostedSessionState {
            tenant_token: persisted.tenant_token,
            token_expires_at_ms: persisted.token_expires_at_ms,
            bindings,
            pending: persisted
                .pending
                .map(|key| parse_hex_hash(&key).map(ChannelKeyId))
                .transpose()?,
            opening_request: persisted.opening_request,
        }
    } else {
        HostedSessionState::default()
    };
    Ok((
        store,
        state,
        pending_outbound,
        local_initiated_close,
        existed,
    ))
}

#[derive(Clone)]
pub(crate) struct WalletHost {
    pub index: usize,
    pub root_key: [u8; 32],
    pub funding_key: Privkey,
    pub lsp_index: usize,
    pub lsp_pubkey: Pubkey,
    pub lsp_slot: LspSlot,
    pub path: PathBuf,
    pub chain: SimulatedChain,
    pub wallets: Wallets,
    pub trace: Trace,
}

impl WalletHost {
    pub async fn run(self) -> Result<()> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            fnn::simulation::register_runtime_rng_slot(handle.id(), 1_000 + self.index as u64);
        }
        let name = WALLET_HOSTS[self.index];
        let store_file = self.path.join("sdk_store.bin");
        let session_file = self.path.join("session_state.json");
        let (store, persisted_state, mut pending_outbound, mut local_initiated_close, existed) =
            load_wallet_files(&store_file, &session_file)?;
        let root_key = RootKey::import(self.root_key)
            .map_err(|err| anyhow!("import wallet root key: {err}"))?;
        let root_signer = if existed {
            RootSigner::open(root_key, store.clone())
                .await
                .map_err(|err| anyhow!("open persisted RootSigner: {err}"))?
        } else {
            RootSigner::create(root_key, store.clone())
                .await
                .map_err(|err| anyhow!("create RootSigner: {err}"))?
        };
        let initial_policy = self.wallets.borrow()[self.index].signing_policy.get();
        let mut session = HostedSession::new(root_signer)
            .with_policy(initial_policy)
            .with_state(persisted_state);
        persist_wallet_files(
            &store,
            &store_file,
            session.state(),
            &pending_outbound,
            &local_initiated_close,
            &session_file,
        )?;

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        let (generation, rpc_control, signing_paused, sdk_fault, sdk_policy) = {
            let mut wallets = self.wallets.borrow_mut();
            let slot = &mut wallets[self.index];
            slot.generation += 1;
            slot.online = true;
            slot.tenant_id = Some(session.tenant_id());
            slot.bound_channels = sorted_bindings(session.state());
            slot.commands = Some(cmd_tx);
            (
                slot.generation,
                slot.rpc.clone(),
                slot.signing_paused.clone(),
                slot.sdk_fault.clone(),
                slot.sdk_policy.clone(),
            )
        };
        record(
            &self.trace,
            format_args!("{name} start {generation} tenant={}", session.tenant_id()),
        );

        let rpc = LspRpcClient {
            wallet_name: name,
            lsp_host: NAMES[self.lsp_index],
            control: rpc_control,
        };
        let wallet_lock = SimulatedChain::wallet_lock_script(self.funding_key.clone());
        let mut authorized_invoices: BTreeMap<Hash256, PaymentAuthorization> = BTreeMap::new();
        let mut poll_tick = tokio::time::interval(WALLET_POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        WalletCommand::Register { reply } => {
                            let res = self.register_tenant(
                                &mut session,
                                &store,
                                &store_file,
                                &pending_outbound,
                                &local_initiated_close,
                                &session_file,
                                &rpc,
                                false,
                            ).await;
                            let _ = reply.send(res);
                        }
                        open @ (WalletCommand::OpenChannel { .. } | WalletCommand::OpenUdtChannel { .. }) => {
                            let (funding_amount, asset, reply) = match open {
                                WalletCommand::OpenChannel { funding_amount, reply } => (funding_amount, None, reply),
                                WalletCommand::OpenUdtChannel { funding_amount, udt_script, reply } => {
                                    (funding_amount, Some(udt_script), reply)
                                }
                                _ => unreachable!("matched wallet channel opening"),
                            };
                            let res = self.open_channel(
                                &mut session,
                                &store,
                                &store_file,
                                &mut pending_outbound,
                                &mut local_initiated_close,
                                &session_file,
                                &rpc,
                                &wallet_lock,
                                funding_amount,
                                asset,
                            ).await;
                            let _ = reply.send(res);
                        }
                        WalletCommand::CreateHoldInvoice { amount, payment_hash, preimage, reply } => {
                            let res = async {
                                let now = self.wallet_now_ms();
                                let auth = authorized_invoices
                                    .get(&payment_hash)
                                    .filter(|existing| existing.amount == amount && existing.inbound)
                                    .cloned()
                                    .unwrap_or_else(|| {
                                        let created = PaymentAuthorization {
                                            payment_hash,
                                            hash_algorithm: fnn::fiber_types::HashAlgorithm::CkbHash,
                                            inbound: true,
                                            amount,
                                            expires_at_ms: now.saturating_add(7_200_000),
                                            min_tlc_expiry_delta_ms: 1,
                                            max_tlc_expiry_ms: now.saturating_add(30 * 86_400_000),
                                        };
                                        authorized_invoices.insert(payment_hash, created.clone());
                                        created
                                    });
                                let channels = sorted_bindings(session.state());
                                ensure!(!channels.is_empty(), "wallet has no bound channel for invoice");
                                for bound_channel in channels {
                                    let signer = session
                                        .channel_signer(bound_channel)
                                        .await
                                        .map_err(|err| anyhow!("channel_signer for invoice: {err}"))?;
                                    signer
                                        .authorize_invoice(auth.clone(), preimage)
                                        .await
                                        .map_err(|err| anyhow!("SDK authorize_invoice: {err}"))?;
                                }
                                persist_wallet_files(
                                    &store,
                                    &store_file,
                                    session.state(),
                                    &pending_outbound,
                                    &local_initiated_close,
                                    &session_file,
                                )?;
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = NewInvoiceParams {
                                    amount,
                                    description: Some("dst-lsp-hold".to_string()),
                                    currency: fiber_json_types::Currency::Fibd,
                                    payment_preimage: None,
                                    payment_hash: Some(payment_hash.into()),
                                    expiry: Some(3600),
                                    fallback_address: None,
                                    final_expiry_delta: None,
                                    udt_type_script: None,
                                    hash_algorithm: Some(fiber_json_types::HashAlgorithm::CkbHash),
                                    allow_mpp: None,
                                    allow_trampoline_routing: Some(true),
                                };
                                match rpc
                                    .call::<InvoiceResult>(Some(&token), "new_invoice", json!([params]))
                                    .await
                                {
                                    Err(err) if is_auth_rejection(&err) => {
                                        self.register_tenant(
                                            &mut session,
                                            &store,
                                            &store_file,
                                            &pending_outbound,
                                            &local_initiated_close,
                                            &session_file,
                                            &rpc,
                                            true,
                                        )
                                        .await?;
                                        let fresh = session
                                            .tenant_token()
                                            .context("wallet not registered after refresh")?
                                            .to_owned();
                                        rpc.call::<InvoiceResult>(
                                            Some(&fresh),
                                            "new_invoice",
                                            json!([params]),
                                        )
                                        .await
                                    }
                                    other => other,
                                }
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::SettleInvoice { payment_hash, preimage, reply } => {
                            let res = async {
                                let verifier = SimChainVerifier {
                                    chain: self.chain.clone(),
                                };
                                let now_ms = self.wallet_now_ms();
                                let channels = sorted_bindings(session.state());
                                let mut authorized = false;
                                let mut last_err: Option<String> = None;
                                for channel_id in &channels {
                                    let signer = session
                                        .channel_signer(*channel_id)
                                        .await
                                        .map_err(|err| anyhow!("channel_signer for settle: {err}"))?;
                                    match signer
                                        .authorize_preimage_release(
                                            payment_hash,
                                            preimage,
                                            now_ms,
                                            &verifier,
                                        )
                                        .await
                                    {
                                        Ok(_) => {
                                            authorized = true;
                                        }
                                        Err(err) => {
                                            let msg = err.to_string();
                                            if msg.contains("unknown invoice")
                                                || msg.contains(
                                                    "invoice is not protected by latest recoverable commitment",
                                                )
                                            {
                                                last_err = Some(msg);
                                                continue;
                                            }
                                            return Err(anyhow!(
                                                "SDK authorize_preimage_release({channel_id}): {err}"
                                            ));
                                        }
                                    }
                                }
                                if !authorized {
                                    bail!(
                                        "no bound channel authorized preimage release for {payment_hash} (last_err={last_err:?})"
                                    );
                                }
                                persist_wallet_files(
                                    &store,
                                    &store_file,
                                    session.state(),
                                    &pending_outbound,
                                    &local_initiated_close,
                                    &session_file,
                                )?;
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = SettleInvoiceParams {
                                    payment_hash: payment_hash.into(),
                                    payment_preimage: preimage.into(),
                                };
                                rpc.call::<Value>(Some(&token), "settle_invoice", json!([params])).await?;
                                Ok(())
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::CancelInvoice { payment_hash, reply } => {
                            let res = async {
                                for channel_id in sorted_bindings(session.state()) {
                                    let signer = session
                                        .channel_signer(channel_id)
                                        .await
                                        .map_err(|err| anyhow!("channel_signer for cancel: {err}"))?;
                                    match signer.authorize_cancellation(payment_hash).await {
                                        Ok(()) => {}
                                        Err(err) if err.to_string().contains("unknown payment") => continue,
                                        Err(err) => return Err(anyhow!("SDK authorize_cancellation: {err}")),
                                    }
                                }
                                persist_wallet_files(
                                    &store,
                                    &store_file,
                                    session.state(),
                                    &pending_outbound,
                                    &local_initiated_close,
                                    &session_file,
                                )?;
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = InvoiceParams {
                                    payment_hash: payment_hash.into(),
                                };
                                rpc.call::<GetInvoiceResult>(Some(&token), "cancel_invoice", json!([params])).await
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::GetInvoice { payment_hash, reply } => {
                            let res = async {
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = GetInvoiceParams {
                                    payment_hash: payment_hash.into(),
                                    tenant_id: None,
                                };
                                rpc.call::<GetInvoiceResult>(Some(&token), "get_invoice", json!([params])).await
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::SendPayment { channel_id, invoice, amount, payment_hash, use_trampoline, reply } => {
                            let res = async {
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let trampoline_hops = use_trampoline.then(|| vec![self.lsp_pubkey.into()]);
                                let make_params = |dry_run: bool| SendPaymentCommandParams {
                                    target_pubkey: None,
                                    amount: None,
                                    payment_hash: None,
                                    final_tlc_expiry_delta: None,
                                    tlc_expiry_limit: None,
                                    invoice: Some(invoice.clone()),
                                    timeout: None,
                                    max_fee_amount: None,
                                    max_fee_rate: None,
                                    max_parts: None,
                                    trampoline_hops: trampoline_hops.clone(),
                                    keysend: None,
                                    udt_type_script: None,
                                    allow_self_payment: None,
                                    custom_records: None,
                                    hop_hints: None,
                                    dry_run: dry_run.then_some(true),
                                };
                                let dry = rpc
                                    .call::<GetPaymentCommandResult>(
                                        Some(&token),
                                        "send_payment",
                                        json!([make_params(true)]),
                                    )
                                    .await?;
                                let now = self.wallet_now_ms();
                                let _ = channel_id;
                                for bound_channel in sorted_bindings(session.state()) {
                                    let signer = session
                                        .channel_signer(bound_channel)
                                        .await
                                        .map_err(|err| anyhow!("channel_signer for payment: {err}"))?;
                                    match signer
                                        .authorize_payment(PaymentAuthorization {
                                            payment_hash,
                                            hash_algorithm: fnn::fiber_types::HashAlgorithm::CkbHash,
                                            inbound: false,
                                            amount: amount.saturating_add(dry.fee),
                                            expires_at_ms: now.saturating_add(7_200_000),
                                            min_tlc_expiry_delta_ms: 1,
                                            max_tlc_expiry_ms: now.saturating_add(30 * 86_400_000),
                                        })
                                        .await
                                    {
                                        Ok(_) => {}
                                        Err(err)
                                            if err
                                                .to_string()
                                                .contains("payment authorization cannot be replaced") =>
                                        {
                                            // Torn dual-file recovery: `sdk_store.bin` already holds
                                            // the durable payment authorization from before the crash
                                            // while `session_state.json` lost `pending_outbound`.
                                            record(
                                                &self.trace,
                                                format_args!(
                                                    "SDK-{} recovered existing durable payment authorization for {payment_hash} after torn dual-file crash",
                                                    self.index
                                                ),
                                            );
                                        }
                                        Err(err) => {
                                            return Err(anyhow!("SDK authorize_payment: {err}"));
                                        }
                                    }
                                }
                                pending_outbound.insert(payment_hash, channel_id);
                                if self.wallets.borrow()[self.index].sdk_fault.get()
                                    == Some(SdkSignerFault::CrashBetweenStoreAndSessionFile)
                                {
                                    self.wallets.borrow()[self.index].sdk_fault.set(None);
                                    {
                                        let mut wallets = self.wallets.borrow_mut();
                                        let slot = &mut wallets[self.index];
                                        slot.sdk_faults_hit += 1;
                                        slot.online = false;
                                    }
                                    persist_store_only(&store, &store_file)?;
                                    record(
                                        &self.trace,
                                        format_args!(
                                            "SDK-{} CrashBetweenStoreAndSessionFile during SendPayment (sdk_store.bin has authorize_payment, session_state.json omits pending_outbound)",
                                            self.index
                                        ),
                                    );
                                    return Err(anyhow!("SDK crash between store and session file"));
                                }
                                persist_wallet_files(
                                    &store,
                                    &store_file,
                                    session.state(),
                                    &pending_outbound,
                                    &local_initiated_close,
                                    &session_file,
                                )?;
                                rpc.call::<GetPaymentCommandResult>(
                                    Some(&token),
                                    "send_payment",
                                    json!([make_params(false)]),
                                )
                                .await
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            if !self.wallets.borrow()[self.index].online {
                                drop(reply);
                                return std::future::pending().await;
                            }
                            let _ = reply.send(res);
                        }
                        WalletCommand::CooperativeClose { channel_id, fee_rate, reply } => {
                            let res = async {
                                local_initiated_close.insert(channel_id, fee_rate);
                                persist_wallet_files(
                                    &store,
                                    &store_file,
                                    session.state(),
                                    &pending_outbound,
                                    &local_initiated_close,
                                    &session_file,
                                )?;
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = ShutdownChannelParams {
                                    channel_id: channel_id.into(),
                                    close_script: Some(wallet_lock.clone().into()),
                                    fee_rate: Some(fee_rate),
                                    force: Some(false),
                                };
                                rpc.call::<Value>(Some(&token), "shutdown_channel", json!([params])).await?;
                                Ok(())
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::ListChannels { reply } => {
                            let res = async {
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = ListChannelsParams {
                                    pubkey: None,
                                    include_closed: Some(true),
                                    only_pending: None,
                                };
                                rpc.call::<ListChannelsResult>(Some(&token), "list_channels", json!([params])).await
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::ReplayLastRegistration { reply } => {
                            let res = async {
                                let params = self.wallets.borrow()[self.index]
                                    .last_registration
                                    .clone()
                                    .context("no previous registration to replay")?;
                                let admin_token = self.admin_token()?;
                                match rpc
                                    .call::<RegisterLspTenantResult>(
                                        Some(&admin_token),
                                        "lsp_register_tenant",
                                        json!([params]),
                                    )
                                    .await
                                {
                                    Ok(_) => Ok("unexpected_ok".to_string()),
                                    Err(err) => Ok(err.to_string()),
                                }
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::ReplayLastChannelSignature { conflicting, reply } => {
                            let res = async {
                                let mut params = self.wallets.borrow()[self.index]
                                    .last_channel_sig
                                    .clone()
                                    .context("no previous channel signature to replay")?;
                                if conflicting {
                                    params.partial_signature[0] ^= 0xff;
                                }
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                match rpc
                                    .call::<SubmitChannelSignatureResult>(
                                        Some(&token),
                                        "submit_channel_signature",
                                        json!([params]),
                                    )
                                    .await
                                {
                                    Ok(result) => Ok(format!("{result:?}")),
                                    Err(err) => Ok(err.to_string()),
                                }
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::ReplayLastWatchtowerSignature { conflicting, reply } => {
                            let res = async {
                                let mut params = self.wallets.borrow()[self.index]
                                    .last_watchtower_sig
                                    .clone()
                                    .context("no previous watchtower signature to replay")?;
                                if conflicting {
                                    if let Some(witness) =
                                        params.signed_transaction.witnesses.first_mut()
                                    {
                                        let mut bytes = witness.as_bytes().to_vec();
                                        if let Some(first) = bytes.first_mut() {
                                            *first ^= 0xff;
                                        } else {
                                            bytes.push(0xff);
                                        }
                                        *witness = ckb_jsonrpc_types::JsonBytes::from_vec(bytes);
                                    }
                                }
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                match rpc
                                    .call::<SubmitWatchtowerSignatureResult>(
                                        Some(&token),
                                        "submit_watchtower_signature",
                                        json!([params]),
                                    )
                                    .await
                                {
                                    Ok(result) => Ok(format!("{result:?}")),
                                    Err(err) => Ok(err.to_string()),
                                }
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::RefreshToken { reply } => {
                            let res = self.register_tenant(
                                &mut session,
                                &store,
                                &store_file,
                                &pending_outbound,
                                &local_initiated_close,
                                &session_file,
                                &rpc,
                                true,
                            ).await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::CreateWatchPreimage { payment_hash, preimage, reply } => {
                            let res = async {
                                let token = session.tenant_token().context("wallet not registered")?.to_owned();
                                let params = CreatePreimageParams {
                                    payment_hash: payment_hash.into(),
                                    preimage: preimage.into(),
                                };
                                rpc.call::<Value>(Some(&token), "create_preimage", json!([params])).await?;
                                Ok(())
                            }.await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::SetSigningPolicy { policy, reply } => {
                            self.wallets.borrow()[self.index].signing_policy.set(policy);
                            session = session.with_policy(policy);
                            let _ = reply.send(Ok(()));
                        }
                        WalletCommand::CurrentToken { reply } => {
                            let _ = reply.send(Ok(session.tenant_token().map(str::to_owned)));
                        }
                        WalletCommand::RpcFlood { spec, reply } => {
                            let res = self.run_rpc_flood(&session, spec).await;
                            let _ = reply.send(res);
                        }
                        WalletCommand::AdminRpc {
                            method,
                            params,
                            reply,
                        } => {
                            let res = async {
                                let admin_token = self.admin_token()?;
                                rpc.call::<Value>(Some(&admin_token), method, params).await
                            }
                            .await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::RawRpc {
                            bearer_token,
                            raw_payload,
                            reply,
                        } => {
                            let res = rpc.send_once(bearer_token.as_deref(), &raw_payload).await;
                            rpc.control.flush_events(&self.trace);
                            let _ = reply.send(res);
                        }
                        WalletCommand::ExerciseSdkRecoveryApis { channel_id, reply } => {
                            let res = async {
                                // 1. `has_verified_opening_exit` on a live bound channel.
                                let signer = session
                                    .channel_signer(channel_id)
                                    .await
                                    .map_err(|err| anyhow!("channel_signer: {err}"))?;
                                let verified_exit = signer
                                    .has_verified_opening_exit()
                                    .await
                                    .map_err(|err| anyhow!("has_verified_opening_exit: {err}"))?;
                                ensure!(
                                    verified_exit,
                                    "bound channel {channel_id} missing verified opening exit"
                                );
                                // 2. `handle_watchtower_rpc_error` quota classification (tenant + global).
                                let mut handler = NoopWatchtowerEventHandler;
                                let tenant_action = session.handle_watchtower_rpc_error(
                                    "watchtower tenant channel quota exceeded",
                                    &mut handler,
                                );
                                let global_action = session.handle_watchtower_rpc_error(
                                    "watchtower global preimage quota exceeded",
                                    &mut handler,
                                );
                                ensure!(
                                    tenant_action.is_some() && global_action.is_some(),
                                    "handle_watchtower_rpc_error returned None for quota error"
                                );
                                // 3. `abandon_pending_channel_opening` on an unbound pending key slot
                                // (verifying it cleans up pending state without touching existing bindings).
                                let _material = session
                                    .allocate_pending_channel()
                                    .await
                                    .map_err(|err| anyhow!("allocate_pending_channel: {err}"))?;
                                let pending_key = session
                                    .state()
                                    .pending
                                    .context("allocate_pending_channel did not set pending key")?;
                                let abandoned = session
                                    .abandon_pending_channel_opening()
                                    .await
                                    .map_err(|err| anyhow!("abandon_pending_channel_opening: {err}"))?;
                                ensure!(
                                    abandoned == pending_key && session.state().pending.is_none(),
                                    "abandon_pending_channel_opening did not clear pending slot"
                                );
                                persist_wallet_files(
                                    &store,
                                    &store_file,
                                    session.state(),
                                    &pending_outbound,
                                    &local_initiated_close,
                                    &session_file,
                                )?;
                                Ok(())
                            }
                            .await;
                            let _ = reply.send(res);
                        }
                    }
                }
                _ = poll_tick.tick() => {
                    if !signing_paused.get() && session.tenant_token().is_some() {
                        match self.poll_all_channels(
                            &mut session,
                            &store,
                            &store_file,
                            &mut pending_outbound,
                            &mut local_initiated_close,
                            &session_file,
                            &rpc,
                            &wallet_lock,
                            &sdk_fault,
                            &sdk_policy,
                        ).await {
                            Ok(true) => {
                                let mut wallets = self.wallets.borrow_mut();
                                let slot = &mut wallets[self.index];
                                slot.online = false;
                                slot.commands = None;
                                return Ok(());
                            }
                            Ok(false) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }
            }
        }
    }

    fn admin_token(&self) -> Result<String> {
        self.lsp_slot
            .borrow()
            .as_ref()
            .map(|handle| handle.admin_token.clone())
            .context("LSP host is offline")
    }

    fn wallet_now_ms(&self) -> u64 {
        let base = fnn::now_timestamp_as_millis_u64();
        let skew = self.wallets.borrow()[self.index].clock_skew_ms.get();
        add_signed_u64(base, skew)
    }

    #[allow(clippy::too_many_arguments)]
    async fn register_tenant(
        &self,
        session: &mut HostedSession<MemoryStore>,
        store: &MemoryStore,
        store_file: &Path,
        pending_outbound: &BTreeMap<Hash256, Hash256>,
        local_initiated_close: &BTreeMap<Hash256, u64>,
        session_file: &Path,
        rpc: &LspRpcClient,
        force: bool,
    ) -> Result<TenantId> {
        if !force && session.tenant_token().is_some() {
            return Ok(session.tenant_id());
        }
        let mut request_id_bytes = [0u8; 32];
        simulation::fill_random(&mut request_id_bytes);
        let request_id = Hash256::from(request_id_bytes);
        let signed_at = self.wallet_now_ms();
        let params = session
            .begin_registration(self.lsp_pubkey, request_id, signed_at)
            .map_err(|err| anyhow!("begin registration: {err}"))?;
        self.wallets.borrow_mut()[self.index].last_registration = Some(params.clone());
        let admin_token = self.admin_token()?;
        let registered: RegisterLspTenantResult = rpc
            .call(Some(&admin_token), "lsp_register_tenant", json!([params]))
            .await?;
        session
            .finish_registration(registered)
            .map_err(|err| anyhow!("finish registration: {err}"))?;
        persist_wallet_files(
            store,
            store_file,
            session.state(),
            pending_outbound,
            local_initiated_close,
            session_file,
        )?;
        if force {
            self.wallets.borrow_mut()[self.index].token_refreshes += 1;
            record(
                &self.trace,
                format_args!(
                    "{} refreshed token tenant={}",
                    WALLET_HOSTS[self.index],
                    session.tenant_id()
                ),
            );
        } else {
            record(
                &self.trace,
                format_args!(
                    "{} registered tenant={}",
                    WALLET_HOSTS[self.index],
                    session.tenant_id()
                ),
            );
        }
        Ok(session.tenant_id())
    }

    #[allow(clippy::too_many_arguments)]
    async fn open_channel(
        &self,
        session: &mut HostedSession<MemoryStore>,
        store: &MemoryStore,
        store_file: &Path,
        pending_outbound: &mut BTreeMap<Hash256, Hash256>,
        local_initiated_close: &mut BTreeMap<Hash256, u64>,
        session_file: &Path,
        rpc: &LspRpcClient,
        wallet_lock: &Script,
        funding_amount: u128,
        funding_udt_type_script: Option<Script>,
    ) -> Result<Hash256> {
        let material = if let Some(key_id) = session.pending_channel_key_id() {
            session
                .open_channel(key_id)
                .await
                .map_err(|err| anyhow!("open pending channel signer: {err}"))?
                .channel_open_material(false)
                .await
                .map_err(|err| anyhow!("pending channel open material: {err}"))?
        } else {
            let material = session
                .allocate_pending_channel()
                .await
                .map_err(|err| anyhow!("allocate pending channel: {err}"))?;
            persist_wallet_files(
                store,
                store_file,
                session.state(),
                pending_outbound,
                local_initiated_close,
                session_file,
            )?;
            material
        };
        let (funding_lock, commitment_lock, commitment_cell_deps) =
            self.chain.opening_network_scripts();
        let commitment_cell_deps = if let Some(udt_script) = &funding_udt_type_script {
            use ckb_types::core::TransactionBuilder;
            use ckb_types::packed::CellOutput;
            use fnn::ckb::contracts::{get_cell_deps_count, Contract};

            // Bootstrap the wallet with a simulator fixture cell. The mock chain builds
            // channel funding drafts without inputs, as it does for the CKB openings.
            let fixture = TransactionBuilder::default()
                .output(
                    CellOutput::new_builder()
                        .capacity(500 * 100_000_000u64)
                        .lock(wallet_lock.clone())
                        .type_(Some(udt_script.clone()).pack())
                        .build(),
                )
                .output_data(funding_amount.to_le_bytes().pack())
                .build();
            self.chain.mint_genesis_tx(fixture);
            get_cell_deps_count(vec![Contract::FundingLock], &funding_udt_type_script)
        } else {
            commitment_cell_deps
        };
        self.chain.ensure_wallet_funded(wallet_lock);
        let network = OpeningNetwork {
            funding_lock,
            commitment_lock,
            commitment_cell_deps,
            epoch_duration_ms: MILLI_SECONDS_PER_EPOCH,
            minimum_shutdown_fee: DEFAULT_MIN_SHUTDOWN_FEE,
        };
        let request = OpenChannelWithExternalFundingParams {
            pubkey: self.lsp_pubkey.into(),
            funding_amount,
            funding_lock_script: wallet_lock.clone().into(),
            funding_lock_script_cell_deps: None,
            funding_udt_type_script: funding_udt_type_script.map(Into::into),
            shutdown_script: wallet_lock.clone().into(),
            public: Some(false),
            commitment_delay_epoch: Some(
                ckb_types::core::EpochNumberWithFraction::new(1, 0, 1)
                    .full_value()
                    .into(),
            ),
            commitment_fee_rate: Some(1_000),
            funding_fee_rate: Some(1_000),
            tlc_expiry_delta: None,
            tlc_min_value: None,
            tlc_fee_proportional_millionths: Some(0),
            max_tlc_value_in_flight: None,
            max_tlc_number_in_flight: None,
            external_channel_signer: Some(fiber_lsp_sdk::json::open_material_to_rpc(&material)),
        };
        let sdk_policy = self.wallets.borrow()[self.index].sdk_policy.clone();
        let arm_opening_tamper =
            sdk_policy.borrow().lsp_tamper == Some(LspTamperKind::OpeningFundingOutputTamper);
        let adapter = SimOpeningAdapter {
            chain: &self.chain,
            wallet_lock,
            rpc,
            session_file,
            store,
            store_file,
            pending_outbound,
            local_initiated_close,
            tamper_opening_output: std::sync::atomic::AtomicBool::new(arm_opening_tamper),
            opening_tamper_applied: std::sync::atomic::AtomicBool::new(false),
        };
        let mut open_result = None;
        for attempt in 0..4 {
            let store_before = store.snapshot().map_err(|err| {
                anyhow!("snapshot signer store before open_tenant_channel: {err}")
            })?;
            match session
                .open_tenant_channel(request.clone(), &network, &adapter, &adapter, &adapter)
                .await
            {
                Ok(result) => {
                    if adapter
                        .opening_tamper_applied
                        .load(std::sync::atomic::Ordering::SeqCst)
                    {
                        sdk_policy.borrow_mut().lsp_tamper = None;
                        bail!(
                            "ORACLE VIOLATION: SDK accepted tampered OpeningFundingOutputTamper channel={}",
                            Hash256::from(result.channel_id)
                        );
                    }
                    open_result = Some(result);
                    break;
                }
                Err(err)
                    if adapter
                        .opening_tamper_applied
                        .load(std::sync::atomic::Ordering::SeqCst) =>
                {
                    sdk_policy.borrow_mut().lsp_tamper = None;
                    let store_after = store.snapshot().map_err(|e| {
                        anyhow!("snapshot signer store after OpeningFundingOutputTamper: {e}")
                    })?;
                    if store_after != store_before {
                        bail!(
                            "ORACLE VIOLATION: SDK rejected OpeningFundingOutputTamper ({err}) yet mutated persistent signer store"
                        );
                    }
                    self.wallets.borrow_mut()[self.index].sdk_rejections_verified += 1;
                    record(
                        &self.trace,
                        format_args!(
                            "{} SDK rejected tampered OpeningFundingOutputTamper with zero store mutation",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    return Err(anyhow!(
                        "SDK rejected tampered OpeningFundingOutputTamper: {err}"
                    ));
                }
                Err(err)
                    if attempt < 3
                        && (err.to_string().contains("simulated dropped")
                            || err.to_string().contains("timeout")) =>
                {
                    rpc.control.flush_events(&self.trace);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                Err(err) => return Err(anyhow!("open_tenant_channel: {err}")),
            }
        }
        let result = open_result.context("open_tenant_channel exhausted retries")?;
        let channel_id: Hash256 = result.channel_id.into();
        persist_wallet_files(
            store,
            store_file,
            session.state(),
            pending_outbound,
            local_initiated_close,
            session_file,
        )?;
        self.wallets.borrow_mut()[self.index].bound_channels = sorted_bindings(session.state());
        record(
            &self.trace,
            format_args!(
                "{} opened external funding draft channel={channel_id}",
                WALLET_HOSTS[self.index]
            ),
        );

        let token = session
            .tenant_token()
            .context("wallet not registered")?
            .to_owned();
        let unsigned_tx: Transaction = result.unsigned_funding_tx.into();
        let sdk_fault = self.wallets.borrow()[self.index].sdk_fault.clone();
        let sdk_policy = self.wallets.borrow()[self.index].sdk_policy.clone();
        for _ in 0..400 {
            match self
                .poll_channel(
                    session,
                    store,
                    store_file,
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                    rpc,
                    &token,
                    channel_id,
                    &sdk_fault,
                    &sdk_policy,
                )
                .await
            {
                Ok(true) => {
                    bail!("simulated SDK signer crash during channel opening {channel_id}");
                }
                Ok(false) => {}
                Err(err) if err.to_string().contains("ORACLE VIOLATION") => {
                    return Err(err);
                }
                Err(_) => {}
            }
            let signer = session
                .channel_signer(channel_id)
                .await
                .map_err(|err| anyhow!("open bound channel signer: {err}"))?;
            let records = signer
                .recovery_records()
                .await
                .map_err(|err| anyhow!("read recovery records: {err}"))?;
            let local_ready = records
                .iter()
                .any(|r| !r.reference.for_remote && r.complete_signature.is_some());
            let remote_ready = records.iter().any(|r| r.reference.for_remote);
            if local_ready && remote_ready {
                let status: GetChannelSigningStatusResult = rpc
                    .call(
                        Some(&token),
                        "get_channel_signing_status",
                        json!([GetChannelSigningStatusParams {
                            channel_id: channel_id.into(),
                        }]),
                    )
                    .await?;
                if matches!(status.status, ChannelSigningStatus::NoSignatureRequired) {
                    if sdk_policy.borrow().refusal == Some(RefusalTarget::OpeningFundingSubmit) {
                        self.wallets.borrow_mut()[self.index].sdk_refusals_hit += 1;
                        record(
                            &self.trace,
                            format_args!(
                                "{} refused OpeningFundingSubmit channel={channel_id}",
                                WALLET_HOSTS[self.index]
                            ),
                        );
                        return Ok(channel_id);
                    }
                    let signed_tx = self
                        .chain
                        .sign_secp256k1_tx(unsigned_tx.clone().into_view(), &self.funding_key)?
                        .data();
                    for submit_attempt in 0..4 {
                        match rpc
                            .call::<SubmitSignedFundingTxResult>(
                                Some(&token),
                                "submit_signed_funding_tx",
                                json!([SubmitSignedFundingTxParams {
                                    channel_id: channel_id.into(),
                                    signed_funding_tx: signed_tx.clone().into(),
                                }]),
                            )
                            .await
                        {
                            Ok(_) => break,
                            Err(err)
                                if submit_attempt < 3
                                    && (err.to_string().contains("simulated dropped")
                                        || err.to_string().contains("timeout")) =>
                            {
                                rpc.control.flush_events(&self.trace);
                                tokio::time::sleep(Duration::from_millis(20)).await;
                            }
                            Err(err) => return Err(err),
                        }
                    }
                    rpc.control.flush_events(&self.trace);
                    record(
                        &self.trace,
                        format_args!(
                            "{} submitted signed funding tx channel={channel_id}",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    return Ok(channel_id);
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        bail!("timed out completing opening commitments for channel {channel_id}")
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_all_channels(
        &self,
        session: &mut HostedSession<MemoryStore>,
        store: &MemoryStore,
        store_file: &Path,
        pending_outbound: &mut BTreeMap<Hash256, Hash256>,
        local_initiated_close: &mut BTreeMap<Hash256, u64>,
        session_file: &Path,
        rpc: &LspRpcClient,
        wallet_lock: &Script,
        sdk_fault: &Cell<Option<SdkSignerFault>>,
        sdk_policy: &RefCell<SdkAdversarialPolicy>,
    ) -> Result<bool> {
        let res = self
            .poll_all_channels_inner(
                session,
                store,
                store_file,
                pending_outbound,
                local_initiated_close,
                session_file,
                rpc,
                wallet_lock,
                sdk_fault,
                sdk_policy,
            )
            .await;
        rpc.control.flush_events(&self.trace);
        res
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_all_channels_inner(
        &self,
        session: &mut HostedSession<MemoryStore>,
        store: &MemoryStore,
        store_file: &Path,
        pending_outbound: &mut BTreeMap<Hash256, Hash256>,
        local_initiated_close: &mut BTreeMap<Hash256, u64>,
        session_file: &Path,
        rpc: &LspRpcClient,
        wallet_lock: &Script,
        sdk_fault: &Cell<Option<SdkSignerFault>>,
        sdk_policy: &RefCell<SdkAdversarialPolicy>,
    ) -> Result<bool> {
        let Some(mut token) = session.tenant_token().map(str::to_owned) else {
            return Ok(false);
        };
        let skip_proactive = self.wallets.borrow()[self.index]
            .skip_proactive_token_refresh
            .get();
        if !skip_proactive && session.is_token_near_expiry(self.wallet_now_ms(), 5_000) {
            record(
                &self.trace,
                format_args!(
                    "{} proactively refreshing near-expiry token via lsp_register_tenant",
                    WALLET_HOSTS[self.index]
                ),
            );
            if self
                .register_tenant(
                    session,
                    store,
                    store_file,
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                    rpc,
                    true,
                )
                .await
                .is_ok()
            {
                if let Some(fresh) = session.tenant_token() {
                    token = fresh.to_owned();
                }
            }
        }
        let channels = sorted_bindings(session.state());
        for channel_id in channels {
            match self
                .poll_channel(
                    session,
                    store,
                    store_file,
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                    rpc,
                    &token,
                    channel_id,
                    sdk_fault,
                    sdk_policy,
                )
                .await
            {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err) if is_auth_rejection(&err) => {
                    record(
                        &self.trace,
                        format_args!(
                            "{} token rejected, refreshing via lsp_register_tenant",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    if self
                        .register_tenant(
                            session,
                            store,
                            store_file,
                            pending_outbound,
                            local_initiated_close,
                            session_file,
                            rpc,
                            true,
                        )
                        .await
                        .is_ok()
                    {
                        if let Some(fresh) = session.tenant_token() {
                            token = fresh.to_owned();
                        }
                    }
                }
                Err(err) if err.to_string().contains("ORACLE VIOLATION") => {
                    return Err(err);
                }
                Err(err) => {
                    if err.to_string().contains("SDK ") {
                        record(
                            &self.trace,
                            format_args!("{} poll_channel error: {err}", WALLET_HOSTS[self.index]),
                        );
                    }
                }
            }
            match self
                .poll_watchtower(
                    session,
                    store,
                    store_file,
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                    rpc,
                    &token,
                    channel_id,
                    wallet_lock,
                    sdk_fault,
                    sdk_policy,
                )
                .await
            {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(err) => {
                    if err.to_string().contains("ORACLE VIOLATION") {
                        return Err(err);
                    }
                    if is_auth_rejection(&err) {
                        record(
                            &self.trace,
                            format_args!(
                                "{} watchtower token rejected, refreshing via lsp_register_tenant",
                                WALLET_HOSTS[self.index]
                            ),
                        );
                        let _ = self
                            .register_tenant(
                                session,
                                store,
                                store_file,
                                pending_outbound,
                                local_initiated_close,
                                session_file,
                                rpc,
                                true,
                            )
                            .await;
                        continue;
                    }
                    let msg = err.to_string();
                    if !msg.contains("timeout")
                        && !msg.contains("simulated dropped")
                        && !msg.contains("Connection refused")
                        && !msg.contains("Broken pipe")
                        && !msg.contains("reset by peer")
                    {
                        record(
                            &self.trace,
                            format_args!(
                                "{} poll_watchtower error: {err}",
                                WALLET_HOSTS[self.index]
                            ),
                        );
                    }
                }
            }
        }
        Ok(false)
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_channel(
        &self,
        session: &mut HostedSession<MemoryStore>,
        store: &MemoryStore,
        store_file: &Path,
        pending_outbound: &mut BTreeMap<Hash256, Hash256>,
        local_initiated_close: &BTreeMap<Hash256, u64>,
        session_file: &Path,
        rpc: &LspRpcClient,
        token: &str,
        channel_id: Hash256,
        sdk_fault: &Cell<Option<SdkSignerFault>>,
        sdk_policy: &RefCell<SdkAdversarialPolicy>,
    ) -> Result<bool> {
        let poll_delay = sdk_policy.borrow().poll_delay;
        if !poll_delay.is_zero() {
            tokio::time::sleep(poll_delay).await;
        }
        // Query RPC evidence for any pending outbound payments before signing
        // TLC removals (matching production external-signer wallet preimage verification).
        let pending_hashes: Vec<Hash256> = pending_outbound.keys().copied().collect();
        if !pending_hashes.is_empty() {
            let mut updated = false;
            for payment_hash in pending_hashes {
                let Ok(payment) = rpc
                    .call::<GetPaymentCommandResult>(
                        Some(token),
                        "get_payment",
                        json!([GetPaymentCommandParams {
                            payment_hash: payment_hash.into(),
                            tenant_id: None,
                        }]),
                    )
                    .await
                else {
                    continue;
                };
                if let Some(preimage) = payment.payment_preimage {
                    for bound_channel in sorted_bindings(session.state()) {
                        let signer = session
                            .channel_signer(bound_channel)
                            .await
                            .map_err(|err| anyhow!("SDK channel_signer({bound_channel}): {err}"))?;
                        match signer
                            .authorize_fulfillment(payment_hash, preimage.into())
                            .await
                        {
                            Ok(()) => {}
                            Err(err) if err.to_string().contains("unknown payment") => continue,
                            Err(err) => {
                                return Err(anyhow!(
                                    "SDK authorize_fulfillment({payment_hash}): {err}"
                                ))
                            }
                        }
                    }
                    pending_outbound.remove(&payment_hash);
                    updated = true;
                } else if payment.status == JsonPaymentStatus::Failed
                    && sdk_fault.get() != Some(SdkSignerFault::DismissNextConfirmation)
                {
                    for bound_channel in sorted_bindings(session.state()) {
                        let signer = session
                            .channel_signer(bound_channel)
                            .await
                            .map_err(|err| anyhow!("SDK channel_signer({bound_channel}): {err}"))?;
                        match signer.authorize_cancellation(payment_hash).await {
                            Ok(()) => {}
                            Err(err) if err.to_string().contains("unknown payment") => continue,
                            Err(err) => {
                                return Err(anyhow!(
                                    "SDK authorize_cancellation({payment_hash}): {err}"
                                ))
                            }
                        }
                    }
                    pending_outbound.remove(&payment_hash);
                    updated = true;
                }
            }
            if updated {
                persist_wallet_files(
                    store,
                    store_file,
                    session.state(),
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                )?;
            }
        }

        let result: GetChannelSigningStatusResult = rpc
            .call(
                Some(token),
                "get_channel_signing_status",
                json!([GetChannelSigningStatusParams {
                    channel_id: channel_id.into(),
                }]),
            )
            .await?;

        if let ChannelSigningStatus::SignatureRequired { transition, .. } = &result.status {
            let refusal = sdk_policy.borrow().refusal;
            if matches_channel_refusal(refusal, *transition) {
                self.wallets.borrow_mut()[self.index].sdk_refusals_hit += 1;
                record(
                    &self.trace,
                    format_args!(
                        "{} refused channel signing transition={transition:?} channel={channel_id}",
                        WALLET_HOSTS[self.index]
                    ),
                );
                return Ok(false);
            }
            let withhold_next = {
                let mut policy = sdk_policy.borrow_mut();
                match policy.client_attack {
                    Some(ClientSignerAttack::WithholdMidPayment { remaining_polls })
                        if remaining_polls > 0 =>
                    {
                        let next = remaining_polls - 1;
                        policy.client_attack =
                            (next > 0).then_some(ClientSignerAttack::WithholdMidPayment {
                                remaining_polls: next,
                            });
                        Some(next)
                    }
                    _ => None,
                }
            };
            if let Some(remaining) = withhold_next {
                self.wallets.borrow_mut()[self.index].malicious_sdk_withhold_handled += 1;
                record(
                    &self.trace,
                    format_args!(
                        "{} malicious SDK WithholdMidPayment stalled transition={transition:?} channel={channel_id} remaining_polls={remaining}",
                        WALLET_HOSTS[self.index]
                    ),
                );
                return Ok(false);
            }
        }

        let is_closing = matches!(
            &result.status,
            ChannelSigningStatus::SignatureRequired {
                transition: ChannelSigningTransition::SendClosingSigned,
                ..
            }
        );
        if let ChannelSigningStatus::SignatureRequired {
            transition: ChannelSigningTransition::SendClosingSigned,
            content,
            ..
        } = &result.status
        {
            if let Ok(m) = fiber_lsp_sdk::json::musig2_from_rpc(content.clone()) {
                if let fnn::fiber_types::Musig2SignableContent::CooperativeCloseTransaction(tx) =
                    m.content
                {
                    let funding_outpoint = tx
                        .raw()
                        .inputs()
                        .get(0)
                        .context("closing tx missing funding input")?
                        .previous_output();
                    if let Some((funding_cell, _)) = self.chain.live_cell(&funding_outpoint) {
                        let input_cap: u64 = funding_cell.capacity().unpack();
                        let output_cap: u64 = tx
                            .raw()
                            .outputs()
                            .into_iter()
                            .map(|o| Unpack::<u64>::unpack(&o.capacity()))
                            .sum();
                        if let Some(fee) = input_cap.checked_sub(output_cap) {
                            let max_close_fee =
                                match local_initiated_close.get(&channel_id).copied() {
                                    Some(fee_rate) => fee_rate
                                        .saturating_mul(2)
                                        .max(DEFAULT_MIN_SHUTDOWN_FEE)
                                        .max(MAX_REMOTE_CLOSE_FEE),
                                    None => MAX_REMOTE_CLOSE_FEE,
                                };
                            if fee > max_close_fee {
                                bail!(
                                    "SDK close fee policy rejected proposed fee {fee} > max_close_fee {max_close_fee} on channel={channel_id}"
                                );
                            }
                            let local_initiated = local_initiated_close.contains_key(&channel_id);
                            let terms = if local_initiated {
                                CloseAuthorization {
                                    fee,
                                    local_fee_share: fee,
                                    remote_fee_share: 0,
                                }
                            } else {
                                CloseAuthorization {
                                    fee,
                                    local_fee_share: 0,
                                    remote_fee_share: fee,
                                }
                            };
                            let signer = session
                                .channel_signer(channel_id)
                                .await
                                .map_err(|err| anyhow!("SDK channel_signer close: {err}"))?;
                            signer
                                .authorize_close(terms)
                                .await
                                .map_err(|err| anyhow!("SDK authorize_close: {err}"))?;
                            persist_wallet_files(
                                store,
                                store_file,
                                session.state(),
                                pending_outbound,
                                local_initiated_close,
                                session_file,
                            )?;
                        }
                    }
                }
            }
        }

        let mut status = result.status;
        let mut tamper_label: Option<&'static str> = None;
        if sdk_fault.get() == Some(SdkSignerFault::TamperNextCommitmentBalance) {
            if let ChannelSigningStatus::SignatureRequired {
                settlement: Some(ref mut settlement),
                ..
            } = status
            {
                sdk_fault.set(None);
                settlement.remote_amount = settlement.remote_amount.saturating_add(1);
                tamper_label = Some("TamperNextCommitmentBalance");
                record(
                    &self.trace,
                    format_args!(
                        "{} injected Byzantine TamperNextCommitmentBalance channel={channel_id}",
                        WALLET_HOSTS[self.index]
                    ),
                );
            }
        } else {
            let tamper = sdk_policy.borrow().lsp_tamper;
            if let Some(tamper) = tamper {
                if let Some(label) = apply_channel_tamper(&mut status, tamper) {
                    sdk_policy.borrow_mut().lsp_tamper = None;
                    tamper_label = Some(label);
                    record(
                        &self.trace,
                        format_args!(
                            "{} injected Byzantine {label} ({tamper:?}) channel={channel_id}",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                }
            }
        }

        let musig2_audit_info: Option<(Vec<u8>, [u8; 32])> = match &status {
            ChannelSigningStatus::SignatureRequired { content, .. } => {
                fiber_lsp_sdk::json::musig2_from_rpc(content.clone())
                    .ok()
                    .map(|m| {
                        let pubnonce =
                            m.v2.as_ref()
                                .map(|v2| v2.public_nonce.serialize().to_vec())
                                .unwrap_or_else(|| m.agg_nonce.serialize().to_vec());
                        // Bind `agg_nonce` together with `signing_message` so reusing a nonce
                        // across two distinct peer nonces for the same message is caught.
                        let mut ctx = Vec::with_capacity(66 + 32);
                        ctx.extend_from_slice(&m.agg_nonce.serialize());
                        ctx.extend_from_slice(&m.content.signing_message());
                        let digest = fnn::fiber::HashAlgorithm::CkbHash.hash(&ctx);
                        (pubnonce, digest)
                    })
            }
            ChannelSigningStatus::NoSignatureRequired => None,
        };

        let store_before = store
            .snapshot()
            .map_err(|err| anyhow!("snapshot signer store before handle_channel_status: {err}"))?;
        let now_ms = self.wallet_now_ms();
        let outcome = match session
            .handle_channel_status(channel_id, status, now_ms)
            .await
        {
            Ok(outcome) => {
                if let Some(label) = tamper_label {
                    bail!(
                        "ORACLE VIOLATION: SDK accepted tampered channel status ({label}) on channel={channel_id}"
                    );
                }
                outcome
            }
            Err(err) => {
                let store_after = store
                    .snapshot()
                    .map_err(|e| anyhow!("snapshot signer store after rejection: {e}"))?;
                if store_after != store_before {
                    bail!(
                        "ORACLE VIOLATION: SDK handle_channel_status({channel_id}) failed ({err}) yet mutated persistent signer store"
                    );
                }
                self.wallets.borrow_mut()[self.index].sdk_rejections_verified += 1;
                if let Some(label) = tamper_label {
                    record(
                        &self.trace,
                        format_args!(
                            "{} SDK rejected tampered {label} with zero store mutation channel={channel_id}",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    return Ok(false);
                }
                return Err(anyhow!("SDK handle_channel_status({channel_id}): {err}"));
            }
        };
        if matches!(
            outcome,
            ProcessOutcome::ReadyToSubmit(SubmitParams::Channel(_))
        ) {
            self.record_musig2_signature_audit(channel_id, musig2_audit_info.clone())?;
        }
        if matches!(
            outcome,
            ProcessOutcome::ReadyToSubmit(SubmitParams::Channel(_))
        ) && matches!(
            sdk_fault.get(),
            Some(
                SdkSignerFault::SkipPersistAfterConfirmCrash
                    | SdkSignerFault::CrashBetweenStoreAndSessionFile
            )
        ) {
            let fault = sdk_fault.take().unwrap();
            self.wallets.borrow_mut()[self.index].sdk_faults_hit += 1;
            if fault == SdkSignerFault::CrashBetweenStoreAndSessionFile {
                persist_store_only(store, store_file)?;
            }
            record(
                &self.trace,
                format_args!(
                    "{} hit SdkSignerFault::{fault:?} channel={channel_id}",
                    WALLET_HOSTS[self.index]
                ),
            );
            return Ok(true);
        }
        if matches!(outcome, ProcessOutcome::NeedConfirmation(_))
            && sdk_fault.get() == Some(SdkSignerFault::DismissNextConfirmation)
        {
            sdk_fault.set(None);
            let store_after = store
                .snapshot()
                .map_err(|e| anyhow!("snapshot signer store after confirmation dismissal: {e}"))?;
            if store_after != store_before {
                bail!(
                    "ORACLE VIOLATION: SDK mutated persistent signer store before user confirmation on channel={channel_id}"
                );
            }
            let mut wallets = self.wallets.borrow_mut();
            wallets[self.index].sdk_faults_hit += 1;
            wallets[self.index].sdk_confirmations_dismissed += 1;
            record(
                &self.trace,
                format_args!(
                    "{} dismissed NeedConfirmation with zero store mutation channel={channel_id}",
                    WALLET_HOSTS[self.index]
                ),
            );
            return Ok(false);
        }
        // Persist SDK nonces & signing state immediately before transmitting any signature.
        persist_wallet_files(
            store,
            store_file,
            session.state(),
            pending_outbound,
            local_initiated_close,
            session_file,
        )?;
        match outcome {
            ProcessOutcome::Idle => Ok(false),
            ProcessOutcome::ReadyToSubmit(SubmitParams::Channel(params)) => {
                if let Some(SdkSignerFault::CrashAfterPersistBeforeSubmit) = sdk_fault.get() {
                    sdk_fault.set(None);
                    self.wallets.borrow_mut()[self.index].sdk_faults_hit += 1;
                    record(
                        &self.trace,
                        format_args!(
                            "{} hit SdkSignerFault::CrashAfterPersistBeforeSubmit channel={channel_id}",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    return Ok(true);
                }
                self.submit_channel_signature_checked(
                    rpc, token, channel_id, params, is_closing, sdk_policy,
                )
                .await?;
                Ok(false)
            }
            ProcessOutcome::NeedConfirmation(pending) => {
                let confirm_now_ms = self.wallet_now_ms();
                let SubmitParams::Channel(params) = session
                    .confirm(pending, confirm_now_ms)
                    .await
                    .map_err(|err| anyhow!("SDK confirm({channel_id}): {err}"))?
                else {
                    bail!("expected channel submit params");
                };
                self.record_musig2_signature_audit(channel_id, musig2_audit_info)?;
                if matches!(
                    sdk_fault.get(),
                    Some(
                        SdkSignerFault::SkipPersistAfterConfirmCrash
                            | SdkSignerFault::CrashAfterPersistBeforeSubmit
                            | SdkSignerFault::CrashBetweenStoreAndSessionFile
                    )
                ) {
                    let fault = sdk_fault.take().unwrap();
                    self.wallets.borrow_mut()[self.index].sdk_faults_hit += 1;
                    match fault {
                        SdkSignerFault::SkipPersistAfterConfirmCrash => {
                            record(
                                &self.trace,
                                format_args!(
                                    "{} hit SdkSignerFault::SkipPersistAfterConfirmCrash channel={channel_id}",
                                    WALLET_HOSTS[self.index]
                                ),
                            );
                            return Ok(true);
                        }
                        SdkSignerFault::CrashBetweenStoreAndSessionFile => {
                            persist_store_only(store, store_file)?;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} hit SdkSignerFault::CrashBetweenStoreAndSessionFile channel={channel_id}",
                                    WALLET_HOSTS[self.index]
                                ),
                            );
                            return Ok(true);
                        }
                        SdkSignerFault::CrashAfterPersistBeforeSubmit => {
                            persist_wallet_files(
                                store,
                                store_file,
                                session.state(),
                                pending_outbound,
                                local_initiated_close,
                                session_file,
                            )?;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} hit SdkSignerFault::CrashAfterPersistBeforeSubmit channel={channel_id}",
                                    WALLET_HOSTS[self.index]
                                ),
                            );
                            return Ok(true);
                        }
                        SdkSignerFault::DismissNextConfirmation
                        | SdkSignerFault::TamperNextCommitmentBalance => {}
                    }
                }
                persist_wallet_files(
                    store,
                    store_file,
                    session.state(),
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                )?;
                self.submit_channel_signature_checked(
                    rpc, token, channel_id, params, is_closing, sdk_policy,
                )
                .await?;
                Ok(false)
            }
            ProcessOutcome::Denied => bail!("SDK denied channel signing request"),
            ProcessOutcome::ReadyToSubmit(SubmitParams::Watchtower(_)) => {
                bail!("unexpected watchtower params for channel status")
            }
        }
    }

    fn record_musig2_signature_audit(
        &self,
        channel_id: Hash256,
        audit_info: Option<(Vec<u8>, [u8; 32])>,
    ) -> Result<()> {
        let Some((pubnonce, digest)) = audit_info else {
            return Ok(());
        };
        let mut wallets = self.wallets.borrow_mut();
        let slot = &mut wallets[self.index];
        slot.musig2_nonce_audits += 1;
        if let Err(err) = slot.musig2_nonce_ledger.record_signature(
            channel_id.as_ref(),
            pubnonce,
            Hash256::from(digest),
        ) {
            let msg = format!(
                "ORACLE VIOLATION: MuSig2 nonce reuse detected on {} channel={channel_id}: {err}",
                WALLET_HOSTS[self.index],
            );
            slot.fatal_nonce_reuse = Some(msg.clone());
            record(&self.trace, &msg);
            bail!("{msg}");
        }
        Ok(())
    }

    async fn submit_channel_signature_checked(
        &self,
        rpc: &LspRpcClient,
        token: &str,
        channel_id: Hash256,
        params: SubmitChannelSignatureParams,
        is_closing: bool,
        sdk_policy: &RefCell<SdkAdversarialPolicy>,
    ) -> Result<()> {
        let attack = sdk_policy.borrow().client_attack;
        match attack {
            Some(ClientSignerAttack::CorruptSignature) => {
                sdk_policy.borrow_mut().client_attack = None;
                let mut bad_params = params.clone();
                // Flip the low-order bit of the scalar so deserialization succeeds and exercises
                // full cryptographic MuSig2 partial-signature verification on the LSP Host.
                bad_params.partial_signature[31] ^= 0x01;
                match rpc
                    .call::<SubmitChannelSignatureResult>(
                        Some(token),
                        "submit_channel_signature",
                        json!([bad_params]),
                    )
                    .await
                {
                    Ok(res) => {
                        bail!(
                            "ORACLE VIOLATION: LSP Host accepted CorruptSignature (res={res:?}) channel={channel_id} request_id={}",
                            bad_params.request_id
                        );
                    }
                    Err(err)
                        if err
                            .to_string()
                            .contains("RPC submit_channel_signature error") =>
                    {
                        if let Ok(after_status) = rpc
                            .call::<GetChannelSigningStatusResult>(
                                Some(token),
                                "get_channel_signing_status",
                                json!([GetChannelSigningStatusParams {
                                    channel_id: channel_id.into(),
                                }]),
                            )
                            .await
                        {
                            match after_status.status {
                                ChannelSigningStatus::SignatureRequired { request_id, .. }
                                    if request_id == params.request_id => {}
                                other => {
                                    bail!(
                                        "ORACLE VIOLATION: LSP Host advanced/mutated signing status after rejecting CorruptSignature channel={channel_id}: expected request_id={}, got {other:?}",
                                        params.request_id
                                    );
                                }
                            }
                        }
                        self.wallets.borrow_mut()[self.index].malicious_sdk_bad_sig_rejected += 1;
                        record(
                            &self.trace,
                            format_args!(
                                "{} malicious SDK CorruptSignature rejected by LSP Host channel={channel_id} request_id={} err={err}",
                                WALLET_HOSTS[self.index], params.request_id
                            ),
                        );
                        return Ok(());
                    }
                    Err(err) => {
                        // Transient transport/auth failure: re-arm so the attack still executes.
                        sdk_policy.borrow_mut().client_attack =
                            Some(ClientSignerAttack::CorruptSignature);
                        return Err(err);
                    }
                }
            }
            Some(ClientSignerAttack::ReplayStaleRequestId) => {
                let stale_opt = self.wallets.borrow()[self.index]
                    .completed_channel_sigs
                    .get(&channel_id)
                    .and_then(|hist| {
                        hist.iter()
                            .find(|sig| sig.request_id != params.request_id)
                            .cloned()
                    });
                if let Some(stale_params) = stale_opt {
                    sdk_policy.borrow_mut().client_attack = None;
                    match rpc
                        .call::<SubmitChannelSignatureResult>(
                            Some(token),
                            "submit_channel_signature",
                            json!([stale_params]),
                        )
                        .await
                    {
                        Ok(SubmitChannelSignatureResult::Applied) => {
                            bail!(
                                "ORACLE VIOLATION: LSP Host Applied replayed stale request_id={} while pending request_id={} on channel={channel_id}",
                                stale_params.request_id,
                                params.request_id
                            );
                        }
                        Ok(SubmitChannelSignatureResult::AlreadyApplied) => {
                            if let Ok(after_status) = rpc
                                .call::<GetChannelSigningStatusResult>(
                                    Some(token),
                                    "get_channel_signing_status",
                                    json!([GetChannelSigningStatusParams {
                                        channel_id: channel_id.into(),
                                    }]),
                                )
                                .await
                            {
                                match after_status.status {
                                    ChannelSigningStatus::SignatureRequired {
                                        request_id, ..
                                    } if request_id == params.request_id => {}
                                    other => {
                                        bail!(
                                            "ORACLE VIOLATION: LSP Host advanced/mutated signing status after ReplayStaleRequestId (AlreadyApplied) channel={channel_id}: expected request_id={}, got {other:?}",
                                            params.request_id
                                        );
                                    }
                                }
                            }
                            self.wallets.borrow_mut()[self.index].malicious_sdk_replay_rejected +=
                                1;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} malicious SDK ReplayStaleRequestId ignored (AlreadyApplied) without advancing pending request_id={} channel={channel_id}",
                                    WALLET_HOSTS[self.index], params.request_id
                                ),
                            );
                            return Ok(());
                        }
                        Err(err)
                            if err
                                .to_string()
                                .contains("RPC submit_channel_signature error") =>
                        {
                            if let Ok(after_status) = rpc
                                .call::<GetChannelSigningStatusResult>(
                                    Some(token),
                                    "get_channel_signing_status",
                                    json!([GetChannelSigningStatusParams {
                                        channel_id: channel_id.into(),
                                    }]),
                                )
                                .await
                            {
                                match after_status.status {
                                    ChannelSigningStatus::SignatureRequired {
                                        request_id, ..
                                    } if request_id == params.request_id => {}
                                    other => {
                                        bail!(
                                            "ORACLE VIOLATION: LSP Host advanced/mutated signing status after rejecting ReplayStaleRequestId channel={channel_id}: expected request_id={}, got {other:?}",
                                            params.request_id
                                        );
                                    }
                                }
                            }
                            self.wallets.borrow_mut()[self.index].malicious_sdk_replay_rejected +=
                                1;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} malicious SDK ReplayStaleRequestId rejected by LSP Host channel={channel_id} stale_request_id={} err={err}",
                                    WALLET_HOSTS[self.index], stale_params.request_id
                                ),
                            );
                            return Ok(());
                        }
                        Err(err) => {
                            sdk_policy.borrow_mut().client_attack =
                                Some(ClientSignerAttack::ReplayStaleRequestId);
                            return Err(err);
                        }
                    }
                }
            }
            _ => {}
        }

        let sign_delay = sdk_policy.borrow().sign_delay;
        if !sign_delay.is_zero() {
            tokio::time::sleep(sign_delay).await;
        }
        self.wallets.borrow_mut()[self.index].last_channel_sig = Some(params.clone());
        let res: SubmitChannelSignatureResult = rpc
            .call(Some(token), "submit_channel_signature", json!([params]))
            .await?;
        {
            let mut wallets = self.wallets.borrow_mut();
            let slot = &mut wallets[self.index];
            match res {
                SubmitChannelSignatureResult::Applied => {
                    slot.channel_sigs_applied += 1;
                    if is_closing {
                        slot.closing_sigs_applied += 1;
                    }
                }
                SubmitChannelSignatureResult::AlreadyApplied => {
                    slot.channel_sigs_already_applied += 1;
                }
            }
            let hist = slot.completed_channel_sigs.entry(channel_id).or_default();
            if !hist.iter().any(|sig| sig.request_id == params.request_id) {
                hist.push(params);
                if hist.len() > 4 {
                    hist.remove(0);
                }
            }
        }
        record(
            &self.trace,
            format_args!(
                "{} submit_channel_signature channel={channel_id} -> {res:?}",
                WALLET_HOSTS[self.index]
            ),
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_watchtower(
        &self,
        session: &mut HostedSession<MemoryStore>,
        store: &MemoryStore,
        store_file: &Path,
        pending_outbound: &BTreeMap<Hash256, Hash256>,
        local_initiated_close: &BTreeMap<Hash256, u64>,
        session_file: &Path,
        rpc: &LspRpcClient,
        token: &str,
        channel_id: Hash256,
        wallet_lock: &Script,
        sdk_fault: &Cell<Option<SdkSignerFault>>,
        sdk_policy: &RefCell<SdkAdversarialPolicy>,
    ) -> Result<bool> {
        let mut result: GetWatchtowerSigningStatusResult = match rpc
            .call(
                Some(token),
                "get_watchtower_signing_status",
                json!([GetWatchtowerSigningStatusParams {
                    channel_id: channel_id.into(),
                }]),
            )
            .await
        {
            Ok(result) => result,
            Err(err) if err.to_string().contains("watched channel not found") => return Ok(false),
            Err(err) => {
                let mut handler = NoopWatchtowerEventHandler;
                let _ = session.handle_watchtower_rpc_error(&err.to_string(), &mut handler);
                return Err(err);
            }
        };
        match &result.status {
            WatchtowerSigningStatus::NoSignatureRequired => return Ok(false),
            WatchtowerSigningStatus::Backoff { .. } => {
                self.wallets.borrow_mut()[self.index].watchtower_backoff_hits += 1;
                return Ok(false);
            }
            WatchtowerSigningStatus::ExternalFundingRequired { .. } => {}
        }
        let refusal = sdk_policy.borrow().refusal;
        if matches!(
            refusal,
            Some(RefusalTarget::All | RefusalTarget::WatchtowerExternalFunding)
        ) {
            self.wallets.borrow_mut()[self.index].sdk_refusals_hit += 1;
            record(
                &self.trace,
                format_args!(
                    "{} refused WatchtowerExternalFunding channel={channel_id}",
                    WALLET_HOSTS[self.index]
                ),
            );
            return Ok(false);
        }
        let WatchtowerSigningStatus::ExternalFundingRequired { content, .. } = &result.status
        else {
            return Ok(false);
        };
        let template_tx: Transaction = content.transaction.clone().into();
        let Some((mut funded_tx, fee)) =
            fund_external_funding_template(&template_tx, wallet_lock.clone(), WATCHTOWER_MAX_FEE)?
        else {
            return Ok(false);
        };
        let verifier = SimChainVerifier {
            chain: self.chain.clone(),
        };
        let first_outpoint = funded_tx
            .raw()
            .inputs()
            .get(0)
            .context("missing commitment input")?
            .previous_output();
        let signer = session
            .channel_signer(channel_id)
            .await
            .map_err(|err| anyhow!("open channel signer for watchtower: {err}"))?;
        let mut source_record = None;
        let records = signer
            .recovery_records()
            .await
            .map_err(|err| anyhow!("load recovery records: {err}"))?;
        for record in &records {
            if verifier
                .verify_commitment_lineage(record.reference.tx_hash, &first_outpoint)
                .await
                .is_ok()
            {
                source_record = Some(record);
                break;
            }
        }
        let source_record = source_record.ok_or_else(|| {
            let known: Vec<_> = records
                .iter()
                .map(|r| {
                    format!(
                        "(remote={},v={},tx={})",
                        r.reference.for_remote, r.reference.version, r.reference.tx_hash
                    )
                })
                .collect();
            anyhow!(
                "watchtower spend outpoint={} has no verified commitment ancestor among [{}]",
                Hash256::from(first_outpoint.tx_hash()),
                known.join(", ")
            )
        })?;
        let source = source_record.reference.clone();
        let udt_type_script = source_record
            .transaction
            .raw()
            .outputs()
            .get(0)
            .and_then(|output| output.type_().to_opt());
        let cell_deps = if udt_type_script.is_some() {
            fnn::ckb::contracts::get_cell_deps(
                vec![fnn::ckb::contracts::Contract::CommitmentLock],
                &udt_type_script,
            )
            .await
            .map_err(|err| anyhow!("simulated UDT settlement cell deps: {err}"))?
            .into_iter()
            .collect()
        } else {
            self.chain.settlement_cell_deps().await
        };
        let auth = OnchainSpendAuthorization {
            source,
            destination: wallet_lock.clone(),
            fee_sponsor_lock: None,
            fee,
            additional_inputs: Vec::new(),
            cell_deps,
        };
        let tamper_label = {
            let tamper = sdk_policy.borrow().lsp_tamper;
            match tamper {
                Some(
                    kind @ (LspTamperKind::WatchtowerFeeDrain { .. }
                    | LspTamperKind::WatchtowerWrongSince { .. }
                    | LspTamperKind::WatchtowerWrongDestination
                    | LspTamperKind::WatchtowerExtraInput),
                ) => {
                    sdk_policy.borrow_mut().lsp_tamper = None;
                    let label = apply_watchtower_tamper(
                        &mut result.status,
                        &template_tx,
                        &mut funded_tx,
                        wallet_lock,
                        kind,
                    );
                    record(
                        &self.trace,
                        format_args!(
                            "{} injected Byzantine {label} ({kind:?}) channel={channel_id}",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    Some(label)
                }
                _ => None,
            }
        };
        let store_before = store.snapshot().map_err(|err| {
            anyhow!("snapshot signer store before handle_watchtower_status_result: {err}")
        })?;
        let now_ms = self.wallet_now_ms();
        let mut handler = NoopWatchtowerEventHandler;
        let (_health, outcome) = match session
            .handle_watchtower_status_result(
                result,
                now_ms,
                Some((funded_tx.into(), auth)),
                &verifier,
                &mut handler,
            )
            .await
        {
            Ok(ok) => {
                if let Some(label) = tamper_label {
                    bail!(
                        "ORACLE VIOLATION: SDK accepted tampered watchtower tx ({label}) on channel={channel_id}"
                    );
                }
                ok
            }
            Err(err) => {
                let store_after = store.snapshot().map_err(|e| {
                    anyhow!("snapshot signer store after watchtower rejection: {e}")
                })?;
                if store_after != store_before {
                    bail!(
                        "ORACLE VIOLATION: SDK handle_watchtower_status_result({channel_id}) failed ({err}) yet mutated persistent signer store"
                    );
                }
                if let Some(label) = tamper_label {
                    self.wallets.borrow_mut()[self.index].sdk_watchtower_rejections_verified += 1;
                    record(
                        &self.trace,
                        format_args!(
                            "{} SDK rejected tampered {label} with zero store mutation channel={channel_id}",
                            WALLET_HOSTS[self.index]
                        ),
                    );
                    return Ok(false);
                }
                return Err(anyhow!("SDK handle_watchtower_status_result: {err}"));
            }
        };
        if matches!(outcome, ProcessOutcome::NeedConfirmation(_))
            && sdk_fault.get() == Some(SdkSignerFault::DismissNextConfirmation)
        {
            sdk_fault.set(None);
            let store_after = store.snapshot().map_err(|e| {
                anyhow!("snapshot signer store after watchtower confirmation dismissal: {e}")
            })?;
            if store_after != store_before {
                bail!(
                    "ORACLE VIOLATION: SDK mutated persistent signer store before watchtower confirmation on channel={channel_id}"
                );
            }
            let mut wallets = self.wallets.borrow_mut();
            wallets[self.index].sdk_faults_hit += 1;
            wallets[self.index].sdk_confirmations_dismissed += 1;
            record(
                &self.trace,
                format_args!(
                    "{} dismissed watchtower NeedConfirmation with zero store mutation channel={channel_id}",
                    WALLET_HOSTS[self.index]
                ),
            );
            return Ok(false);
        }
        persist_wallet_files(
            store,
            store_file,
            session.state(),
            pending_outbound,
            local_initiated_close,
            session_file,
        )?;
        let params: SubmitWatchtowerSignatureParams = match outcome {
            ProcessOutcome::ReadyToSubmit(SubmitParams::Watchtower(params)) => params,
            ProcessOutcome::NeedConfirmation(pending) => {
                let confirm_now_ms = self.wallet_now_ms();
                let SubmitParams::Watchtower(params) = session
                    .confirm_external_funding_onchain(pending, &verifier, confirm_now_ms)
                    .await
                    .map_err(|err| anyhow!("SDK confirm_external_funding_onchain: {err}"))?
                else {
                    bail!("expected watchtower submit params");
                };
                if matches!(
                    sdk_fault.get(),
                    Some(
                        SdkSignerFault::SkipPersistAfterConfirmCrash
                            | SdkSignerFault::CrashAfterPersistBeforeSubmit
                            | SdkSignerFault::CrashBetweenStoreAndSessionFile
                    )
                ) {
                    let fault = sdk_fault.take().unwrap();
                    self.wallets.borrow_mut()[self.index].sdk_faults_hit += 1;
                    match fault {
                        SdkSignerFault::SkipPersistAfterConfirmCrash => {
                            record(
                                &self.trace,
                                format_args!(
                                    "{} hit watchtower SdkSignerFault::SkipPersistAfterConfirmCrash channel={channel_id}",
                                    WALLET_HOSTS[self.index]
                                ),
                            );
                            return Ok(true);
                        }
                        SdkSignerFault::CrashBetweenStoreAndSessionFile => {
                            persist_store_only(store, store_file)?;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} hit watchtower SdkSignerFault::CrashBetweenStoreAndSessionFile channel={channel_id}",
                                    WALLET_HOSTS[self.index]
                                ),
                            );
                            return Ok(true);
                        }
                        SdkSignerFault::CrashAfterPersistBeforeSubmit => {
                            persist_wallet_files(
                                store,
                                store_file,
                                session.state(),
                                pending_outbound,
                                local_initiated_close,
                                session_file,
                            )?;
                            record(
                                &self.trace,
                                format_args!(
                                    "{} hit watchtower SdkSignerFault::CrashAfterPersistBeforeSubmit channel={channel_id}",
                                    WALLET_HOSTS[self.index]
                                ),
                            );
                            return Ok(true);
                        }
                        SdkSignerFault::DismissNextConfirmation
                        | SdkSignerFault::TamperNextCommitmentBalance => {}
                    }
                }
                persist_wallet_files(
                    store,
                    store_file,
                    session.state(),
                    pending_outbound,
                    local_initiated_close,
                    session_file,
                )?;
                params
            }
            ProcessOutcome::Idle => return Ok(false),
            other => bail!("unexpected watchtower signing outcome: {other:?}"),
        };
        let watchtower_delay = sdk_policy.borrow().watchtower_delay;
        if !watchtower_delay.is_zero() {
            tokio::time::sleep(watchtower_delay).await;
        }
        self.wallets.borrow_mut()[self.index].last_watchtower_sig = Some(params.clone());
        let res: SubmitWatchtowerSignatureResult = rpc
            .call(Some(token), "submit_watchtower_signature", json!([params]))
            .await?;
        let mut wallets = self.wallets.borrow_mut();
        match res {
            SubmitWatchtowerSignatureResult::Applied => {
                wallets[self.index].watchtower_sigs_applied += 1;
            }
            SubmitWatchtowerSignatureResult::AlreadyApplied => {
                wallets[self.index].watchtower_sigs_already_applied += 1;
            }
        }
        record(
            &self.trace,
            format_args!(
                "{} submit_watchtower_signature channel={channel_id} -> {res:?}",
                WALLET_HOSTS[self.index]
            ),
        );
        Ok(false)
    }

    async fn run_rpc_flood(
        &self,
        session: &HostedSession<MemoryStore>,
        spec: RpcFloodSpec,
    ) -> Result<RpcFloodReport> {
        let lsp_host = NAMES[self.lsp_index];
        let concurrency = spec.concurrency.max(1);
        let total = spec.total_requests;
        let current_token = session.tenant_token().map(str::to_owned);

        enum FloodRequest {
            Envelope(String),
            Oversized {
                declared_len: u32,
                payload_len: usize,
            },
        }

        let template = match spec.kind {
            RpcFloodKind::ValidBurst {
                token,
                method,
                params,
            } => {
                let auth_token = token.or(current_token);
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": method,
                    "params": params,
                })
                .to_string();
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: auth_token,
                    payload,
                })?)
            }
            RpcFloodKind::MalformedJson { raw_payload } => {
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: current_token,
                    payload: raw_payload,
                })?)
            }
            RpcFloodKind::OversizedFrame {
                declared_len,
                payload_len,
            } => FloodRequest::Oversized {
                declared_len,
                payload_len,
            },
            RpcFloodKind::OversizedBody { body_len } => {
                let pad = "a".repeat(body_len);
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "list_channels",
                    "params": [{"padding": pad}],
                })
                .to_string();
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: current_token,
                    payload,
                })?)
            }
            RpcFloodKind::OversizedBatch { count } => {
                let batch: Vec<Value> = (0..count)
                    .map(|idx| {
                        json!({
                            "jsonrpc": "2.0",
                            "id": idx + 1,
                            "method": "list_channels",
                            "params": [{"include_closed": true}],
                        })
                    })
                    .collect();
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: current_token,
                    payload: serde_json::to_string(&batch)?,
                })?)
            }
            RpcFloodKind::ReplayedLastRegistration => {
                let params = self.wallets.borrow()[self.index]
                    .last_registration
                    .clone()
                    .context("no previous registration to flood-replay")?;
                let admin_token = self.admin_token()?;
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "lsp_register_tenant",
                    "params": [params],
                })
                .to_string();
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: Some(admin_token),
                    payload,
                })?)
            }
            RpcFloodKind::ReplayedLastChannelSig => {
                let params = self.wallets.borrow()[self.index]
                    .last_channel_sig
                    .clone()
                    .context("no previous channel signature to flood-replay")?;
                let token = current_token.context("wallet not registered")?;
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "submit_channel_signature",
                    "params": [params],
                })
                .to_string();
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: Some(token),
                    payload,
                })?)
            }
            RpcFloodKind::RevokedToken {
                token,
                method,
                params,
            } => {
                let payload = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": method,
                    "params": params,
                })
                .to_string();
                FloodRequest::Envelope(serde_json::to_string(&WireRpcEnvelope {
                    token: Some(token),
                    payload,
                })?)
            }
        };

        enum ReqOutcome {
            Ok,
            RpcError,
            TransportError,
        }

        let mut report = RpcFloodReport::default();
        let mut inflight = JoinSet::new();
        let mut launched = 0usize;

        let spawn_one = |inflight: &mut JoinSet<ReqOutcome>, template: &FloodRequest| match template
        {
            FloodRequest::Envelope(envelope) => {
                let envelope = envelope.clone();
                inflight.spawn_local(async move {
                    let res = tokio::time::timeout(RPC_TIMEOUT, async {
                        let mut socket = TcpStream::connect((lsp_host, LSP_RPC_PORT)).await?;
                        write_message(&mut socket, &envelope).await?;
                        read_message(&mut socket).await
                    })
                    .await;
                    match res {
                        Ok(Ok(body)) => match serde_json::from_str::<Value>(&body) {
                            Ok(Value::Array(items))
                                if !items.is_empty()
                                    && items.iter().any(|item| {
                                        item.get("error").is_none() && item.get("result").is_some()
                                    }) =>
                            {
                                ReqOutcome::Ok
                            }
                            Ok(val)
                                if val.get("error").is_none() && val.get("result").is_some() =>
                            {
                                ReqOutcome::Ok
                            }
                            _ => ReqOutcome::RpcError,
                        },
                        _ => ReqOutcome::TransportError,
                    }
                });
            }
            FloodRequest::Oversized {
                declared_len,
                payload_len,
            } => {
                let declared_len = *declared_len;
                let payload_len = *payload_len;
                inflight.spawn_local(async move {
                    let res = tokio::time::timeout(RPC_TIMEOUT, async {
                        let mut socket = TcpStream::connect((lsp_host, LSP_RPC_PORT)).await?;
                        socket.write_u32(declared_len).await?;
                        if payload_len > 0 {
                            let bytes = vec![b'x'; payload_len];
                            socket.write_all(&bytes).await?;
                        }
                        read_message(&mut socket).await
                    })
                    .await;
                    match res {
                        Ok(Ok(body)) => match serde_json::from_str::<Value>(&body) {
                            Ok(Value::Array(items))
                                if !items.is_empty()
                                    && items.iter().any(|item| {
                                        item.get("error").is_none() && item.get("result").is_some()
                                    }) =>
                            {
                                ReqOutcome::Ok
                            }
                            Ok(val)
                                if val.get("error").is_none() && val.get("result").is_some() =>
                            {
                                ReqOutcome::Ok
                            }
                            _ => ReqOutcome::RpcError,
                        },
                        _ => ReqOutcome::TransportError,
                    }
                });
            }
        };

        while launched < total && inflight.len() < concurrency {
            spawn_one(&mut inflight, &template);
            launched += 1;
        }
        while let Some(res) = inflight.join_next().await {
            report.sent += 1;
            match res {
                Ok(ReqOutcome::Ok) => report.ok += 1,
                Ok(ReqOutcome::RpcError) => report.rpc_errors += 1,
                Ok(ReqOutcome::TransportError) | Err(_) => report.transport_errors += 1,
            }
            if launched < total {
                spawn_one(&mut inflight, &template);
                launched += 1;
            }
        }
        record(
            &self.trace,
            format_args!(
                "{} RpcFlood complete sent={} ok={} rpc_err={} transport_err={}",
                WALLET_HOSTS[self.index],
                report.sent,
                report.ok,
                report.rpc_errors,
                report.transport_errors
            ),
        );
        Ok(report)
    }
}

fn matches_channel_refusal(
    refusal: Option<RefusalTarget>,
    transition: ChannelSigningTransition,
) -> bool {
    match refusal {
        Some(RefusalTarget::All) => true,
        Some(RefusalTarget::Transition(expected)) => expected == transition,
        _ => false,
    }
}

fn add_signed_u128(value: u128, delta: i128) -> u128 {
    if delta >= 0 {
        value.saturating_add(delta as u128)
    } else {
        value.saturating_sub(delta.unsigned_abs())
    }
}

fn add_signed_u64(value: u64, delta: i64) -> u64 {
    if delta >= 0 {
        value.saturating_add(delta as u64)
    } else {
        value.saturating_sub(delta.unsigned_abs())
    }
}

fn apply_channel_tamper(
    status: &mut ChannelSigningStatus,
    kind: LspTamperKind,
) -> Option<&'static str> {
    match (status, kind) {
        (
            ChannelSigningStatus::SignatureRequired {
                settlement: Some(ref mut settlement),
                ..
            },
            LspTamperKind::CommitmentBalance { delta },
        ) => {
            let next = add_signed_u128(settlement.remote_amount, delta);
            settlement.remote_amount = if next == settlement.remote_amount {
                settlement.remote_amount.saturating_add(1)
            } else {
                next
            };
            Some("CommitmentBalance")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                ref mut content,
                settlement: Some(ref mut settlement),
                ..
            },
            LspTamperKind::ConsistentCommitmentBalance { delta },
        ) => {
            let fiber_json_types::Musig2SignableContent::CommitmentTransaction {
                ref mut transaction,
            } = content.content
            else {
                return None;
            };
            let shift = delta.max(1);
            // Shift from the larger side so both sides stay strictly above CKB reserves and pass
            // `validate_total`, isolating the `local != snapshot.data.local_amount` check.
            if settlement.remote_amount >= settlement.local_amount
                && settlement.remote_amount >= shift
            {
                settlement.remote_amount -= shift;
                settlement.local_amount = settlement.local_amount.checked_add(shift)?;
            } else if settlement.local_amount >= shift {
                settlement.local_amount -= shift;
                settlement.remote_amount = settlement.remote_amount.checked_add(shift)?;
            } else {
                return None;
            }
            let (internal_data, local_key, remote_key, for_remote) =
                fiber_lsp_sdk::json::settlement_from_rpc(settlement).ok()?;
            let new_hash = fnn::fiber_types::settlement_witness_hash(
                &internal_data,
                for_remote,
                local_key,
                remote_key,
            );
            let tx: Transaction = transaction.clone().into();
            let mut outputs: Vec<_> = tx.raw().outputs().into_iter().collect();
            let first = outputs.first_mut()?;
            let mut args = first.lock().args().raw_data().to_vec();
            const COMMITMENT_LOCK_SETTLEMENT_HASH_OFFSET: usize = 36;
            const COMMITMENT_LOCK_SETTLEMENT_HASH_LEN: usize = 20;
            let start = COMMITMENT_LOCK_SETTLEMENT_HASH_OFFSET;
            let end = start + COMMITMENT_LOCK_SETTLEMENT_HASH_LEN;
            if args.len() < end {
                return None;
            }
            args[start..end].copy_from_slice(&new_hash);
            let new_lock = first.lock().as_builder().args(args.pack()).build();
            *first = first.clone().as_builder().lock(new_lock).build();
            let tampered = tx
                .into_view()
                .as_advanced_builder()
                .set_outputs(outputs)
                .build()
                .data();
            *transaction = tampered.into();
            Some("ConsistentCommitmentBalance")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                settlement: Some(ref mut settlement),
                ..
            },
            LspTamperKind::SettlementTlcAmount { delta },
        ) => {
            let first = settlement.tlcs.first_mut()?;
            let next = add_signed_u128(first.payment_amount, delta);
            first.payment_amount = if next == first.payment_amount {
                first.payment_amount.saturating_add(1)
            } else {
                next
            };
            Some("SettlementTlcAmount")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                settlement: Some(ref mut settlement),
                ..
            },
            LspTamperKind::SettlementTlcExpiry { delta },
        ) => {
            let first = settlement.tlcs.first_mut()?;
            let next = add_signed_u64(first.expiry, delta);
            first.expiry = if next == first.expiry {
                first.expiry.saturating_add(1)
            } else {
                next
            };
            Some("SettlementTlcExpiry")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                settlement: Some(ref mut settlement),
                ..
            },
            LspTamperKind::DropFirstTlc,
        ) => {
            if settlement.tlcs.is_empty() {
                return None;
            }
            settlement.tlcs.remove(0);
            Some("DropFirstTlc")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                settlement: Some(ref mut settlement),
                ..
            },
            LspTamperKind::ExcessWitnessTlcCount,
        ) => {
            let template = settlement.tlcs.first().cloned()?;
            let target_len = fnn::fiber_types::MAX_WITNESS_TLC_COUNT + 1;
            let mut next_id: u64 = 10_000;
            while settlement.tlcs.len() < target_len {
                let mut extra = template.clone();
                extra.tlc_id = next_id;
                next_id += 1;
                settlement.tlcs.push(extra);
            }
            Some("ExcessWitnessTlcCount")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                ref mut content, ..
            },
            LspTamperKind::BadCommitmentNumber { delta },
        ) => {
            let orig = content.slot.commitment_number;
            let next = add_signed_u64(orig, delta);
            content.slot.commitment_number = if next == orig { orig ^ 1 } else { next };
            Some("BadCommitmentNumber")
        }
        (
            ChannelSigningStatus::SignatureRequired {
                ref mut content, ..
            },
            LspTamperKind::ClosingOutputTamper { drain_shannons },
        ) => {
            let fiber_json_types::Musig2SignableContent::CooperativeCloseTransaction {
                ref mut transaction,
            } = content.content
            else {
                return None;
            };
            let tx: Transaction = transaction.clone().into();
            let mut outputs: Vec<_> = tx.raw().outputs().into_iter().collect();
            let first = outputs.first_mut()?;
            let cap: u64 = first.capacity().unpack();
            *first = first
                .clone()
                .as_builder()
                .capacity(cap.saturating_sub(drain_shannons.max(1)))
                .build();
            let tampered = tx
                .into_view()
                .as_advanced_builder()
                .set_outputs(outputs)
                .build()
                .data();
            *transaction = tampered.into();
            Some("ClosingOutputTamper")
        }
        _ => None,
    }
}

fn apply_watchtower_tamper(
    status: &mut WatchtowerSigningStatus,
    template_tx: &Transaction,
    funded_tx: &mut Transaction,
    wallet_lock: &Script,
    kind: LspTamperKind,
) -> &'static str {
    match kind {
        LspTamperKind::WatchtowerFeeDrain { extra_fee } => {
            let mut outputs: Vec<_> = funded_tx.raw().outputs().into_iter().collect();
            if let Some(payout) = outputs.last_mut() {
                let cap: u64 = payout.capacity().unpack();
                let drained = cap.saturating_sub(extra_fee.max(1));
                *payout = payout.clone().as_builder().capacity(drained).build();
                *funded_tx = funded_tx
                    .clone()
                    .into_view()
                    .as_advanced_builder()
                    .set_outputs(outputs)
                    .build()
                    .data();
            }
            "WatchtowerFeeDrain"
        }
        LspTamperKind::WatchtowerWrongSince { since } => {
            let mut inputs: Vec<CellInput> = funded_tx.raw().inputs().into_iter().collect();
            if let Some(first) = inputs.first_mut() {
                *first = first.clone().as_builder().since(since).build();
                *funded_tx = funded_tx
                    .clone()
                    .into_view()
                    .as_advanced_builder()
                    .set_inputs(inputs)
                    .build()
                    .data();
            }
            if let WatchtowerSigningStatus::ExternalFundingRequired {
                ref mut content,
                ref mut required_expiry_since,
                ..
            } = status
            {
                let mut tmpl_inputs: Vec<CellInput> =
                    template_tx.raw().inputs().into_iter().collect();
                if let Some(first) = tmpl_inputs.first_mut() {
                    *first = first.clone().as_builder().since(since).build();
                    let tampered_template = template_tx
                        .clone()
                        .into_view()
                        .as_advanced_builder()
                        .set_inputs(tmpl_inputs)
                        .build()
                        .data();
                    content.transaction = tampered_template.into();
                }
                if since != 0 {
                    *required_expiry_since = Some(since);
                }
            }
            "WatchtowerWrongSince"
        }
        LspTamperKind::WatchtowerWrongDestination => {
            let mut outputs: Vec<_> = funded_tx.raw().outputs().into_iter().collect();
            if let Some(payout) = outputs.last_mut() {
                let bogus_lock = Script::new_builder()
                    .code_hash(wallet_lock.code_hash())
                    .hash_type(wallet_lock.hash_type())
                    .args([0xdeu8, 0xad, 0xbe, 0xef].pack())
                    .build();
                *payout = payout.clone().as_builder().lock(bogus_lock).build();
                *funded_tx = funded_tx
                    .clone()
                    .into_view()
                    .as_advanced_builder()
                    .set_outputs(outputs)
                    .build()
                    .data();
            }
            "WatchtowerWrongDestination"
        }
        LspTamperKind::WatchtowerExtraInput => {
            let mut inputs: Vec<CellInput> = funded_tx.raw().inputs().into_iter().collect();
            let bogus_outpoint = OutPoint::new(
                ckb_types::packed::Byte32::from_slice(&[0xfe; 32]).unwrap(),
                7,
            );
            inputs.push(CellInput::new(bogus_outpoint, 0));
            *funded_tx = funded_tx
                .clone()
                .into_view()
                .as_advanced_builder()
                .set_inputs(inputs)
                .build()
                .data();
            "WatchtowerExtraInput"
        }
        _ => "UnknownWatchtowerTamper",
    }
}

fn is_auth_rejection(err: &anyhow::Error) -> bool {
    let msg = err.to_string().to_ascii_lowercase();
    msg.contains("unauthorized")
        || msg.contains("revoked")
        || msg.contains("biscuit")
        || msg.contains("invalid token")
        || msg.contains("forbidden")
        || msg.contains("authentication")
}

fn sorted_bindings(state: &HostedSessionState) -> Vec<Hash256> {
    let mut channels: Vec<_> = state.bindings.keys().copied().collect();
    channels.sort();
    channels
}

fn fund_external_funding_template(
    template: &Transaction,
    destination: Script,
    max_fee: u64,
) -> Result<Option<(Transaction, u64)>> {
    let mut outputs: Vec<_> = template.raw().outputs().into_iter().collect();
    let payout_idx = outputs
        .len()
        .checked_sub(1)
        .context("external-funding template missing payout output")?;
    let payout_capacity: u64 = outputs[payout_idx].capacity().unpack();
    outputs[payout_idx] = outputs[payout_idx]
        .clone()
        .as_builder()
        .lock(destination)
        .build();
    let with_destination = template
        .clone()
        .into_view()
        .as_advanced_builder()
        .set_outputs(outputs.clone())
        .build();
    let fee = (with_destination.data().serialized_size_in_block() as u64).max(1_000);
    if fee > max_fee {
        bail!("watchtower fee {fee} exceeds max_fee {max_fee}");
    }
    let Some(adjusted_capacity) = payout_capacity.checked_sub(fee) else {
        return Ok(None);
    };
    let payout_data_len = template
        .raw()
        .outputs_data()
        .get(payout_idx)
        .map(|d| d.raw_data().len())
        .unwrap_or(0);
    let min_capacity = outputs[payout_idx]
        .occupied_capacity(ckb_types::core::Capacity::bytes(payout_data_len)?)?
        .as_u64();
    if adjusted_capacity < min_capacity {
        return Ok(None);
    }
    outputs[payout_idx] = outputs[payout_idx]
        .clone()
        .as_builder()
        .capacity(adjusted_capacity)
        .build();
    let funded = with_destination
        .as_advanced_builder()
        .set_outputs(outputs)
        .build()
        .data();
    Ok(Some((funded, fee)))
}

async fn write_message(socket: &mut TcpStream, value: &str) -> io::Result<()> {
    if value.len() > MAX_RPC_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized LSP RPC message",
        ));
    }
    socket.write_u32(value.len() as u32).await?;
    socket.write_all(value.as_bytes()).await
}

async fn read_message(socket: &mut TcpStream) -> io::Result<String> {
    let length = socket.read_u32().await? as usize;
    if length > MAX_RPC_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized LSP RPC message",
        ));
    }
    let mut bytes = vec![0; length];
    socket.read_exact(&mut bytes).await?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
