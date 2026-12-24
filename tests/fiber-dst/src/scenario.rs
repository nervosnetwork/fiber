use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{FiberActorCommand, Hash256};
use fnn::simulation;
use rand::{rngs::StdRng, Rng, SeedableRng};
use tokio::sync::oneshot;

use crate::harness::{Harness, HarnessOptions, LspSetup, EPOCH, TICK};
use crate::host::Trace;
use crate::tower::TowerMode;

pub use self::faults::{with_fault_profile_override, FaultProfile};

mod adversarial;
mod byzantine;
pub mod coverage;
mod dos;
mod exhaustion;
mod extreme;
mod faults;
mod funding;
mod fuzz;
mod hardening;
mod hardening_review;
mod historical;
mod liveness;
mod lsp;
mod onchain;
mod pr_gaps;
mod real_funding;
mod review_repros;
mod routes;
pub mod spec;
mod subsystems;
mod swarm;
mod two_node;
mod udt;
mod write_boundary;

const PHASE_TICKS: usize = 6_000;

fn domain_rng(seed: u64, domain: &[u8; 8]) -> StdRng {
    StdRng::seed_from_u64(seed ^ u64::from_le_bytes(*domain))
}

fn swarm_tower_mode(seed: u64) -> TowerMode {
    if domain_rng(seed, b"towermod").random() {
        TowerMode::BuiltIn
    } else {
        TowerMode::External
    }
}

fn swarm_shared_external_watchtower(seed: u64) -> bool {
    let mut rng = domain_rng(seed, b"shrwtmod");
    if FaultProfile::from_seed(seed) == FaultProfile::WatchtowerHostile {
        rng.random_ratio(2, 3)
    } else {
        rng.random_ratio(1, 4)
    }
}

#[derive(Clone, Copy, Debug)]
enum InWaveChainFaultTarget {
    Node(usize),
    Tower(usize),
    Both { node: usize, tower: usize },
}

#[derive(Clone, Copy, Debug)]
struct InWaveChainFaultBurst {
    start: Duration,
    end: Duration,
    target: InWaveChainFaultTarget,
    fault: crate::chain_fault::ChainFault,
    armed: bool,
    healed: bool,
    hits_before: usize,
}

struct InWaveChainFaultScheduler {
    bursts: Vec<InWaveChainFaultBurst>,
    cutoff: Duration,
    fired_any: bool,
}

impl InWaveChainFaultScheduler {
    fn new(
        seed: u64,
        node_count: usize,
        shared_external_tower: bool,
        now: Duration,
        stop: Duration,
    ) -> Option<Self> {
        let mut rng = domain_rng(seed, b"inwvckbf");
        if node_count == 0 || !rng.random_bool(0.5) {
            return None;
        }
        let wave_ms = stop.saturating_sub(now).as_millis() as u64;
        let window_ms = wave_ms.saturating_add(400).max(120);
        let burst_count = rng.random_range(3..=5usize);
        let slot_ms = (window_ms / burst_count as u64).max(35);
        let mut bursts = Vec::with_capacity(burst_count);
        for idx in 0..burst_count {
            let slot_start = idx as u64 * slot_ms + 15;
            let jitter = rng.random_range(0..=(slot_ms / 3).max(1));
            let start = now + Duration::from_millis(slot_start + jitter);
            let duration_ms = rng.random_range(10..=30u64);
            let end = start + Duration::from_millis(duration_ms);
            let node = rng.random_range(0..node_count);
            let tower = if shared_external_tower { 0 } else { node };
            let target = match rng.random_range(0..3) {
                0 => InWaveChainFaultTarget::Node(node),
                1 => InWaveChainFaultTarget::Tower(tower),
                _ => InWaveChainFaultTarget::Both { node, tower },
            };
            let fault = match idx % 4 {
                0 => crate::chain_fault::ChainFault::Slow(Duration::from_millis(
                    rng.random_range(15..=40),
                )),
                1 => crate::chain_fault::ChainFault::Timeout(Duration::from_millis(
                    rng.random_range(15..=30),
                )),
                2 => crate::chain_fault::ChainFault::IndexerLag(rng.random_range(1..=6)),
                _ => crate::chain_fault::ChainFault::Offline,
            };
            bursts.push(InWaveChainFaultBurst {
                start,
                end,
                target,
                fault,
                armed: false,
                healed: false,
                hits_before: 0,
            });
        }
        let cutoff = bursts
            .iter()
            .map(|b| b.end)
            .max()
            .unwrap_or(stop)
            .saturating_add(Duration::from_millis(10));
        Some(Self {
            bursts,
            cutoff,
            fired_any: false,
        })
    }

    fn total_hits(runtime: &Harness, target: InWaveChainFaultTarget) -> usize {
        match target {
            InWaveChainFaultTarget::Node(n) => runtime.chain_hits.get(n).map_or(0, Vec::len),
            InWaveChainFaultTarget::Tower(t) => runtime.tower_hits.get(t).map_or(0, Vec::len),
            InWaveChainFaultTarget::Both { node, tower } => {
                runtime.chain_hits.get(node).map_or(0, Vec::len)
                    + runtime.tower_hits.get(tower).map_or(0, Vec::len)
            }
        }
    }

    fn apply(
        runtime: &Harness,
        target: InWaveChainFaultTarget,
        fault: crate::chain_fault::ChainFault,
    ) {
        match target {
            InWaveChainFaultTarget::Node(n) => {
                if let Some(access) = runtime.chain_access.get(n) {
                    access.set(fault);
                }
            }
            InWaveChainFaultTarget::Tower(t) => {
                if let Some(tower) = runtime.watchtowers.as_ref().and_then(|w| w.get(t)) {
                    tower.access.set(fault);
                }
            }
            InWaveChainFaultTarget::Both { node, tower } => {
                if let Some(access) = runtime.chain_access.get(node) {
                    access.set(fault);
                }
                if let Some(t) = runtime.watchtowers.as_ref().and_then(|w| w.get(tower)) {
                    t.access.set(fault);
                }
            }
        }
    }

    fn nudge(runtime: &Harness, target: InWaveChainFaultTarget) {
        let nudge_node = |n: usize| {
            if runtime.node_available(n) {
                let slots = runtime.nodes.borrow();
                if let Some(live) = slots.get(n).and_then(|s| s.node.as_ref()) {
                    let _ = crate::host::send(
                        &live.actor,
                        fnn::fiber::NetworkActorMessage::new_command(
                            FiberActorCommand::CheckChannelsShutdown,
                        ),
                    );
                }
            }
        };
        let nudge_tower = |t: usize| {
            if let Some(actor) = runtime
                .watchtowers
                .as_ref()
                .and_then(|w| w.get(t))
                .and_then(|tower| tower.actor.borrow().clone())
            {
                let _ =
                    crate::host::send(&actor, fnn::watchtower::WatchtowerMessage::PeriodicCheck);
            }
        };
        match target {
            InWaveChainFaultTarget::Node(n) => nudge_node(n),
            InWaveChainFaultTarget::Tower(t) => nudge_tower(t),
            InWaveChainFaultTarget::Both { node, tower } => {
                nudge_node(node);
                nudge_tower(tower);
            }
        }
    }

    fn advance_before_step(&mut self, runtime: &Harness) {
        let now = runtime.elapsed();
        for burst in &mut self.bursts {
            if !burst.armed && now >= burst.start && now < burst.end {
                burst.armed = true;
                burst.hits_before = Self::total_hits(runtime, burst.target);
                Self::apply(runtime, burst.target, burst.fault);
                Self::nudge(runtime, burst.target);
                runtime.note(format_args!(
                    "in-wave CKB fault armed target={:?} fault={:?} dur={}ms",
                    burst.target,
                    burst.fault,
                    burst.end.saturating_sub(burst.start).as_millis()
                ));
            } else if burst.armed && !burst.healed && now >= burst.end {
                burst.healed = true;
                Self::apply(
                    runtime,
                    burst.target,
                    crate::chain_fault::ChainFault::Healthy,
                );
                runtime.note(format_args!(
                    "in-wave CKB fault healed target={:?} fault={:?}",
                    burst.target, burst.fault
                ));
            }
        }
        if now >= self.cutoff {
            self.heal_all(runtime);
        }
    }

    fn observe_after_step(&mut self, runtime: &Harness, coverage: &crate::oracle::CoverageTracker) {
        for burst in &mut self.bursts {
            if burst.armed && Self::total_hits(runtime, burst.target) > burst.hits_before {
                if !self.fired_any {
                    self.fired_any = true;
                }
                coverage.hit("in_wave_ckb_chain_fault");
                burst.hits_before = Self::total_hits(runtime, burst.target);
            }
        }
    }

    fn heal_all(&mut self, runtime: &Harness) {
        for burst in &mut self.bursts {
            if burst.armed && !burst.healed {
                burst.healed = true;
                Self::apply(
                    runtime,
                    burst.target,
                    crate::chain_fault::ChainFault::Healthy,
                );
                runtime.note(format_args!(
                    "in-wave CKB fault healed target={:?} fault={:?}",
                    burst.target, burst.fault
                ));
            }
        }
    }
}

thread_local! {
    static CLOCK_OFFSET_MS: Cell<i64> = const { Cell::new(0) };
    static DRIVER_ELAPSED_MS: Cell<u64> = const { Cell::new(0) };
    static RUNTIME_NODE_MAP: RefCell<HashMap<tokio::runtime::Id, usize>> = RefCell::new(HashMap::new());
    static NODE_CLOCK_SKEW_MS: RefCell<BTreeMap<usize, i64>> = const { RefCell::new(BTreeMap::new()) };
    static IN_WAVE_CHAIN_FAULTS: RefCell<Option<InWaveChainFaultScheduler>> = const { RefCell::new(None) };
}

/// Associate the active Turmoil host Tokio runtime with node `index` so per-node clock skew applies
/// automatically to all `fnn::now_timestamp_as_millis_u64()` / `system_time_now()` calls on that node.
pub(crate) fn register_host_runtime(node: usize) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        RUNTIME_NODE_MAP.with_borrow_mut(|map| {
            map.insert(handle.id(), node);
        });
    }
}

/// Global unskewed virtual Unix clock in milliseconds (unaffected by per-node clock skew).
pub(crate) fn unskewed_virtual_time_ms() -> u64 {
    let base_ms = turmoil::since_epoch()
        .map(|time| time.as_millis() as u64)
        .unwrap_or_else(|| EPOCH.as_millis() as u64 + DRIVER_ELAPSED_MS.get());
    base_ms.saturating_add_signed(CLOCK_OFFSET_MS.get())
}
const FUNDING_AMOUNT: u128 = 100_000 * 100_000_000;

/// Fault scheduling policy for random exploration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RandomFaultPolicy {
    /// Use the original payment-wave windows.
    Windows,
    /// Use one continuous schedule through boot, funding, and payments.
    Continuous,
    /// Fund the topology first, then run the continuous payment schedule.
    Payments,
}

/// Individual adversarial hardening probes covering split-write crashes, offer-ID watchtower
/// collision, default manual-accept TTL, reconnect churn timeout bounds, and finalized hosted
/// tenant idle eviction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardeningProbe {
    /// Crash between `remove_payment_hold_tlc` and channel-state persistence during settlement.
    SplitWriteHoldCrash,
    /// Malicious `OpenChannelV2` reusing an active channel ID must not prune watchtower state.
    OfferCollisionWatchtower,
    /// Ordinary manual-accept offer must survive past the 5-minute external-funding timeout.
    ManualAcceptDefaultTtl,
    /// Disconnect during `Syncing` after an offline interval must not charge offline wait time.
    OfflineSyncingDisconnectNoFalseForceClose,
    /// Re-signing the same unacknowledged commitment must preserve the cumulative wait deadline.
    SameNumberResignPreservesDeadline,
    /// Finalized force-closed hosted tenant channel with retained TLC must become evictable.
    FinalizedForceCloseHostedTenantIdle,
    /// Upstream force-closed channel must keep preimage relay recoverable until watchtower receives it.
    UpstreamForceClosePreimageRelay,
    /// Cooperative close first inclusion must preserve watchtower watch until confirmation depth.
    CoopCloseReorgPreservesWatch,
    /// Crash between saving a committed MPP shard and indexing its hold row must recover all shards.
    MppSplitWriteHoldRecovery,
    /// Commitment ack and shutdown deadlines must resume independently across reconnects.
    IndependentCommitAndShutdownDeadlines,
    /// Re-signing an unacknowledged commitment via external signer must preserve the resumed deadline.
    ExternalSignerResignPreservesDeadline,
    /// Hosted tenant with undelivered `session.remove_effects` must remain active against eviction.
    HostedTenantPendingDeliveryBlocksEviction,
    /// Restart must reconcile and delete stale hold rows left under a `Received` invoice without preimage.
    OrphanHoldRowCleanedAfterRestart,
    /// Dual observation of a cooperative close by scanner and tracer must emit one `ChannelClosed` event.
    SingleCloseNotificationOnDualObservation,
    /// Direct `AcceptChannel` by temp ID must reject an offer past its expiry TTL before maintenance sweep.
    ExpiredOfferRejectedOnDirectAccept,
    /// SDK refund inference must reject snapshots exceeding `MAX_WITNESS_TLC_COUNT` before scanning.
    SdkOversizedSnapshotBoundedBeforeRefundScan,
    /// CH-01: Wrong-asset CKB TLC on a force-closed channel must not count toward a UDT MPP invoice.
    CrossAssetForceCloseMppSettlement,
    /// DIFF-01: Peer `ShutdownV2` during an active hold TLC must not allow `settle_invoice` after expiry.
    ShutdownHoldInvoiceExpiredSettle,
    /// CH-02: Wrong-asset TLC must not persist custom_records, and onion preimage must not bypass hold invoice.
    PreValidationStoreWritesAndHoldPreimage,
    /// CH-03: Excessive `commitment_fee_rate` in `OpenChannelV2` must be rejected before blocking shutdown.
    UnboundedCommitmentFeeRateBlocksShutdown,
    /// CH-04: Oversized peer `close_script` in `ShutdownV2` must not inflate initiator fee past local budget.
    OversizedPeerCloseScriptInflatesFee,
    /// PR #1798 #7: Backup-restored `ChannelState::Stale` channel must not publish `Received` on hold recovery.
    StaleChannelHoldRecovery,
    /// PR #1798 Review #1: Underpaid MPP manual hold invoice must reject `settle_invoice` without leaking preimage.
    PartialMppPreimageLeak,
    /// PR #1798 Review #2: Queued `RemoveTlcFail` competitor must not hide valid committed single-path winner on restart.
    SinglePathQueuedFailWinnerRecovery,
    /// PR #1798 Review #3: Hosted tenant in `ShuttingDown` cooperative close must not be evicted as idle.
    LspEvictDuringCoopClose,
    /// PR #1798 Review #4: Stale hold row on stopped closed channel with `RemoveTlcFail` (no `AppliedFlags::REMOVE`) must be retired.
    StoppedChannelHoldExpiryLoop,
    /// PR #1798 Review #8: Replayed `ChannelClosed` after crash must still clean up watchtower watch.
    ActorlessCloseWatchtowerLeak,
    /// PR #1798 Review #9: Rejected context-scoped JSON-RPC notifications must stay silent.
    RpcNotificationSilent,
    /// PR #1798 Review #10: CKB reorg restoring a spent funding cell must not drop its ChannelUpdate.
    GossipReorgSpentFundingCell,
    /// PR #1798 Reviews #5/#6/#7: CCH LND capacity eviction, live creator reservation, and bounded reconciliation.
    CchLndCapacityEviction,
}

/// The scenario whose execution the seed controls.
#[derive(Clone, Copy, Debug)]
pub enum Scenario {
    /// Force close a CKB channel and execute settlement through the real watchtower.
    WatchtowerSettlement,
    /// Supersede a round's CommitmentSignedV2 variant, force close, and settle via watchtower.
    WatchtowerSuperseded,
    /// Crash the receiver after it commits an incoming V2 commitment, before it sends the ACK.
    CrashBeforeAck,
    /// Exercise faults and recovery during serial payments across a two-node channel.
    TwoNodeFaults,
    /// Run concurrent bidirectional payments under independently scheduled faults.
    Swarm,
    /// Exercise seeded startup, funding, repeated payment waves, and recovery.
    Random {
        /// Number of payment orders in the workload, excluding probes.
        payments: usize,
        /// Number of workload waves across which to spread the payment orders.
        phases: usize,
        /// Policy controlling when a run can inject faults.
        fault_policy: RandomFaultPolicy,
        /// Whether to co-host an LSP service and external `fiber-lsp-sdk` wallet hosts in the mesh.
        lsp: bool,
    },
    /// Exercise every fault adapter against real nodes.
    Faults,
    /// Crash a forwarding node with a persisted downstream fulfillment.
    Multihop,
    /// Recover a two-path payment after one of its relay nodes crashes.
    Mpp,
    /// Drop one funding frame, verify a clean two-sided abort, and retry.
    FundingAbortRecovery,
    /// Reconnect after one endpoint misses the final funding signatures.
    FundingSignatureReplay,
    /// Interrupt an opening during or immediately after its durable channel ID rewrite.
    ChannelIdRewrite {
        /// Crash after commit before the notification, or inject an SQLite sync error.
        after_commit: bool,
    },
    /// Interrupt deletion of one aborted funding attempt while sibling channels are active.
    ParallelFundingCleanup,
    /// Open multiple channels on one peer link and verify each funding outcome.
    ParallelFunding {
        /// Drop a funding update for one attempt and check abort isolation.
        mixed: bool,
    },
    /// Buffer hosted LSP payments while an external SDK wallet is offline, restart LSP,
    /// and verify both recovery and long-offline buffer expiry.
    LspOfflineDelivery,
    /// Inject abrupt crashes, dropped responses, duplicate/conflicting signatures, and
    /// long-offline force-close self-funded watchtower settlement against an external SDK wallet.
    LspSignerFaults,
    /// Race two full-value payers on distinct channels against a single-path immediate invoice.
    SinglePathDoublePay,
    /// Exercise SigningPolicy::Manual confirmation dismissal, Byzantine commitment tampering,
    /// and mixed batch fulfill+refund commitments against an external SDK wallet.
    LspSignerAdversarial,
    /// Exercise force-close micro-boundaries: PeerFailRecordedBeforeAck and RemoveConfirmedBeforeRelay.
    ForceCloseAdversarial,
    /// Exercise multi-hop UDT channels, relay crash at ForwardFulfill, and UDT hold-invoice cancellation.
    UdtMultihop,
    /// Exercise peer blackholes, malicious delays, and autonomous timeout/expiry force-closes.
    LivenessHangAndAutoForceClose,
    /// Exercise permanent SDK refusal during open/TLC updates, TxAbort while awaiting signature, and auto force-close.
    SdkPermanentRefusalAndEscape,
    /// Exercise hung cooperative close escalation to force-close (both P2P and SDK refusal) and close races.
    ShutdownEscalationAndRace,
    /// Exercise P2P frame/DoS floods (oversized, malformed, duplicate, OpenChannelV2, TLC/gossip) with sibling non-starvation.
    PeerProtocolDosAndFlood,
    /// Exercise NET-01..NET-05 regressions (gossip limiter exhaustion, Cursor::max ban bypass,
    /// unauthenticated CKB RPC / unbounded backlog, phantom channel injection, shutdown short-args panic).
    GossipNetSecurityRegressions,
    /// Exercise NET-06, NET-07, and TM-03 regressions (inbound peer eviction order & p2p_peers leak,
    /// Sybil unaccepted OpenChannelV2 flood isolation, and 2^64 fee rate truncation/rejection).
    NetworkTypesSecurityRegressions,
    /// Exercise LSP JSON-RPC floods (malformed, oversized, revoked Biscuit, replayed) and offline buffer DoS with non-starvation.
    LspRpcAndBufferDos,
    /// Exercise revoked stale commitment broadcast (watchtower penalty sweep) and full Byzantine LSP/watchtower tampering.
    ByzantineStaleAndTamper,
    /// Exercise aggressive exhaustion & race probes (coop-vs-force close race, reconnect timeout reset, DB write amplification, global pending open exhaustion).
    AdversarialExhaustionAndRaces,
    /// Exercise LSP exhaustion & tamper probes (opening/closing/watchtower-extra-input tampers, slow signer deadline race, SendClosingSigned refusal eviction starvation).
    LspAdversarialExhaustion,
    /// Exercise seeded stateful malicious-peer protocol fuzzer across all 5 channel lifecycle states.
    ProtocolStateMachineFuzz,
    /// Exercise one targeted adversarial hardening probe.
    HardeningProbe(HardeningProbe),
    /// Exercise core subsystems (StoreActor backup/restore/zero-cache, GossipPolicyState/cursors,
    /// CCH state-machine persistence, and CKB mempool/reorg/-1111/pagination) under determinism.
    SubsystemSuite,
    /// Exercise Track B P0 historical security & funds-at-risk regression probes on real actors.
    HistoricalP0Regressions,
    /// Regression for LSP-01: cross-tenant duplicate payment_hash must not block victim deliveries.
    LspCrossTenantDeliveryIsolation,
    /// Regression for LSP-02: idle active tenants must be automatically LRU-evicted so cold
    /// tenants are never locked out of RPCs or incoming payments while busy tenants stay protected.
    LspActiveTenantLruEviction,
    /// Regression for RPC-01: watchtower JSON-RPC notifications (standalone & batch) must not spoof RpcContext.
    RpcWatchtowerNotifySpoofing,
    /// WT-01: Counterparty settles balance slot first while unexpired HTLC remains in pending_htlcs;
    /// watchtower must claim the HTLC with preimage instead of looping on an invalid terminal sweep.
    WatchtowerTerminalSweepPendingHtlc,
    /// WT-02: Counterparty submits a combined terminal settlement witness containing both 0xFE/0xFF
    /// and an HTLC preimage unlock (in both orders); watchtower must preserve the preimage proof.
    WatchtowerCombinedTerminalWitness,
    /// CCH-01: Outgoing LND payment with 1..=599s remaining expiry must be rejected instead of
    /// truncating cltv_limit to 0 (unbounded CLTV in LND).
    CchZeroCltvLimit,
    /// CCH-02: Fiber `PaymentChanged(Failed)` for the same `payment_hash` must not cancel an
    /// active `SendBTC` hold invoice whose outgoing backend is Lightning.
    CchPaymentSourceIsolation,
    /// CCH-03: 100 unpaid orders must not starve subsequent valid orders for 36h, and
    /// `CchMessage::ReceiveBTC` must not block `CchActor::handle` inline on I/O.
    CchTrackerStarvationAndReceiveNonblocking,
    /// Amountless (`amount: None`) manual MPP invoice with a partial shard on a force-closed
    /// channel awaiting on-chain settlement must stay `Open` until the full total arrives.
    AmountlessMppPartialOnchain,
    /// PR #1798 Issue #4: Crash after deleting the last `payment_hold_tlc` row and failing
    /// `CKB_INVOICE_STATUS_PREFIX` write must still recover expiry on restart instead of leaving
    /// the invoice stuck in `Received` forever.
    HoldExpirySplitWriteCrash,
    /// PR #1798 Issue #5: Restarting `CchActor` with an `IncomingAccepted` incoming Lightning
    /// (`ReceiveBTC`) order must restore its accepted status in `LndTrackerActor` so capacity
    /// pressure after `UNPAID_TRACKER_RESERVATION_TTL_SECS` never evicts it as unpaid.
    CchRestartAcceptedEviction,
    /// Live CCH `SendBTC` (Fiber -> BTC) force-close + 1-block reorg + `CchActor` restart
    /// on-chain settlement, plus LND failure + Fiber node & `CchActor` restart clean hold cancel.
    CchSendBtcForceCloseReorg,
    /// PR #1798 Issue #6: Legitimately signed stale `ChannelAnnouncement` referencing a spent
    /// `FundingLock` cell must be dropped without banning the relaying peer or stalling active
    /// sync, while a forged spent-cell announcement must still penalize/ban the sender.
    GossipStaleSpentAnnouncement,
    /// PR #1798 Issue #8: Evicting an idle tenant when the replacement tenant's runtime fails
    /// to start must still clear the evicted tenant's `ready_tenants` entry so its status
    /// never reports `Cold` with `channel.online == true`.
    LspEvictionStartFailure,
    /// Watchtower reorg resubmission regression: evict confirmed watchtower settlement tx
    /// via chain reorg while keeping commitment confirmed, and verify autonomous resweep.
    OnchainWatchtowerReorgResweep,
    /// On-chain timeout-vs-preimage race regression: adversarial payer force-closes near
    /// TLC expiry while payee reveals preimage; verify payee watchtower wins via preimage.
    OnchainTimeoutPreimageRace,
    /// Deterministic write-boundary / Nth-write crash sweep across a multi-write protocol flow.
    WriteBoundarySweep,
    /// PR #1904: small `max_tlc_number_in_flight` slot exhaustion must not blackhole route.
    Pr1904TlcSlotRouting,
    /// PR #1888: valid private-addr `NodeAnnouncement` must not ban peer; forged sig still bans.
    Pr1888PrivateAddrGossip,
    /// PR #1893: `ChannelRpcServer::list_channels` must omit TLCs marked `AppliedFlags::REMOVE`.
    Pr1893ListChannelsRemovedTlc,
    /// PR #1830 review hardening: intermediate opening states block LRU eviction.
    Pr1830ReviewHardening,
    /// PR #1831 review hardening: MPP settlement & consistency hardening.
    Pr1831ReviewHardening,
    /// PR #1827 reverse conflict + draft-fixes (`5649de39` / `62330aa7`).
    Pr1827AndDraftFixes,
    /// M4: 64 mixed in-flight TLCs force-closed through real RISC-V commitment settlement.
    ExtremeHighDensityHtlcForceClose,
    /// M4: 5-block deep chain reorg across 3-node multi-channel topology.
    ExtremeDeepReorgMultiChannel,
    /// M4: 4-node 3-hop concurrent force-close cascade + IndexerLag(8) + RBF storm.
    ExtremeCascadeForceCloseSplitBrainRbf,
    /// M4: ±10-15min clock skew + NTP jump + one-way eclipse + same-tick conflicting RPCs.
    ExtremeClockSkewEclipseConflictingRpc,
    /// Pending PR #1767: concurrent overpaying hold TLC rejected while first fulfilling.
    Pr1767ConcurrentOverpayHold,
    /// Pending PR #1900: MPP payer restart recovers failed first-hop shard after reconnect.
    Pr1900MppRestartFirstHop,
    /// Pending PR #1532: 21 invalid-channel frames disconnect & ban peer for 10m.
    Pr1532InvalidChannelMsgBan,
    /// Pending PR #1851: external-signer premature `0xFE`/`0xFF` party settlement guard.
    Pr1851PrematurePartySettlement,
}

/// Exercise real Fiber actors and return the logical trace for cross-process replay.
/// Failures include the seed and the events preceding the failed assertion.
pub fn run(scenario: Scenario, seed: u64) -> Result<Vec<String>> {
    Ok(run_with_report(scenario, seed)?.trace)
}

/// Exercise real Fiber actors and return both the logical replay trace and structured
/// armed-vs-fired telemetry + deterministic state/trace digests.
pub fn run_with_report(scenario: Scenario, seed: u64) -> Result<crate::oracle::RunOutput> {
    let trace = Trace::default();
    let coverage = crate::oracle::CoverageTracker::default();
    coverage.register_default_never_gates();
    let state_digest_cell = std::cell::RefCell::new(String::new());
    let disk_fault_hit_cell = std::cell::Cell::new(false);
    let result: Result<()> = crate::oracle::with_error_oracle(|error_oracle| {
        let run_result = simulation::run(seed ^ 0x0066_6962_6572, virtual_time, || {
            fiber_lsp_sdk::with_simulation_rng(simulation::fill_random, || {
                struct ResetClock;
                impl Drop for ResetClock {
                    fn drop(&mut self) {
                        CLOCK_OFFSET_MS.set(0);
                        DRIVER_ELAPSED_MS.set(0);
                        RUNTIME_NODE_MAP.with_borrow_mut(HashMap::clear);
                        NODE_CLOCK_SKEW_MS.with_borrow_mut(BTreeMap::clear);
                        IN_WAVE_CHAIN_FAULTS.with_borrow_mut(Option::take);
                    }
                }
                CLOCK_OFFSET_MS.set(0);
                DRIVER_ELAPSED_MS.set(0);
                RUNTIME_NODE_MAP.with_borrow_mut(HashMap::clear);
                NODE_CLOCK_SKEW_MS.with_borrow_mut(BTreeMap::clear);
                IN_WAVE_CHAIN_FAULTS.with_borrow_mut(Option::take);
                let _clock = ResetClock;
                let directory = tempfile::tempdir()?;
                let topology = if let Scenario::Random {
                    payments, phases, ..
                } = scenario
                {
                    ensure!(
                        phases > 0 && phases <= payments,
                        "random requires 1 <= phases <= payments"
                    );
                    Some(swarm::random::Topology::generate(seed))
                } else {
                    None
                };
                let edges: &[(usize, usize)] = match scenario {
                    Scenario::Multihop
                    | Scenario::UdtMultihop
                    | Scenario::HistoricalP0Regressions
                    | Scenario::LivenessHangAndAutoForceClose
                    | Scenario::PeerProtocolDosAndFlood
                    | Scenario::ProtocolStateMachineFuzz
                    | Scenario::ExtremeDeepReorgMultiChannel
                    | Scenario::ExtremeClockSkewEclipseConflictingRpc
                    | Scenario::HardeningProbe(HardeningProbe::UpstreamForceClosePreimageRelay) => {
                        &[(0, 1), (1, 2)]
                    }
                    Scenario::ExtremeCascadeForceCloseSplitBrainRbf => &[(0, 1), (1, 2), (2, 3)],
                    Scenario::AdversarialExhaustionAndRaces
                    | Scenario::NetworkTypesSecurityRegressions => {
                        &[(0, 1), (2, 1), (3, 1), (4, 1), (5, 1), (6, 1)]
                    }
                    Scenario::SinglePathDoublePay => &[(0, 2), (1, 2)],
                    Scenario::HardeningProbe(
                        HardeningProbe::MppSplitWriteHoldRecovery
                        | HardeningProbe::CrossAssetForceCloseMppSettlement
                        | HardeningProbe::PartialMppPreimageLeak,
                    ) => &[(0, 1), (0, 2), (2, 1)],
                    Scenario::HardeningProbe(
                        HardeningProbe::SinglePathQueuedFailWinnerRecovery,
                    ) => &[(0, 1), (2, 1)],
                    Scenario::ByzantineStaleAndTamper => &[(0, 1), (0, 2)],
                    Scenario::LspCrossTenantDeliveryIsolation => &[(0, 1), (2, 1)],
                    Scenario::Mpp | Scenario::Swarm | Scenario::ForceCloseAdversarial => {
                        &[(0, 1), (0, 2), (1, 3), (2, 3)]
                    }
                    Scenario::Pr1900MppRestartFirstHop => &[(0, 1), (0, 2), (1, 3), (2, 3), (0, 4)],
                    Scenario::Pr1904TlcSlotRouting => &[(0, 1), (1, 2)],
                    Scenario::Random { .. } => &topology.as_ref().expect("random topology").links,
                    _ => &[(0, 1)],
                };
                let is_lsp_fixture = matches!(
                    scenario,
                    Scenario::LspOfflineDelivery
                        | Scenario::LspSignerFaults
                        | Scenario::LspSignerAdversarial
                        | Scenario::SdkPermanentRefusalAndEscape
                        | Scenario::ShutdownEscalationAndRace
                        | Scenario::LspRpcAndBufferDos
                        | Scenario::ByzantineStaleAndTamper
                        | Scenario::LspAdversarialExhaustion
                        | Scenario::LspCrossTenantDeliveryIsolation
                        | Scenario::LspActiveTenantLruEviction
                        | Scenario::LspEvictionStartFailure
                        | Scenario::Pr1830ReviewHardening
                        | Scenario::RpcWatchtowerNotifySpoofing
                        | Scenario::HardeningProbe(
                            HardeningProbe::FinalizedForceCloseHostedTenantIdle
                                | HardeningProbe::HostedTenantPendingDeliveryBlocksEviction
                                | HardeningProbe::LspEvictDuringCoopClose
                        )
                );
                let random_has_lsp = matches!(scenario, Scenario::Random { lsp: true, .. });
                let has_lsp = is_lsp_fixture || random_has_lsp;
                // Random exploration has a watchdog per stage, including the protocol's MPP hold timer.
                let duration = if topology.is_some() {
                    Duration::MAX
                } else {
                    Duration::from_secs(900)
                };
                let continuous = matches!(scenario, Scenario::Random { fault_policy, .. }
                if fault_policy != RandomFaultPolicy::Windows);
                let tower_mode = if is_lsp_fixture
                    || matches!(
                        scenario,
                        Scenario::ForceCloseAdversarial
                            | Scenario::UdtMultihop
                            | Scenario::HistoricalP0Regressions
                            | Scenario::LivenessHangAndAutoForceClose
                            | Scenario::PeerProtocolDosAndFlood
                            | Scenario::AdversarialExhaustionAndRaces
                            | Scenario::ProtocolStateMachineFuzz
                            | Scenario::WatchtowerTerminalSweepPendingHtlc
                            | Scenario::WatchtowerCombinedTerminalWitness
                            | Scenario::AmountlessMppPartialOnchain
                            | Scenario::OnchainWatchtowerReorgResweep
                            | Scenario::CchSendBtcForceCloseReorg
                            | Scenario::OnchainTimeoutPreimageRace
                            | Scenario::WriteBoundarySweep
                            | Scenario::Pr1827AndDraftFixes
                            | Scenario::ExtremeHighDensityHtlcForceClose
                            | Scenario::ExtremeDeepReorgMultiChannel
                            | Scenario::ExtremeCascadeForceCloseSplitBrainRbf
                            | Scenario::ExtremeClockSkewEclipseConflictingRpc
                            | Scenario::HardeningProbe(
                                HardeningProbe::SameNumberResignPreservesDeadline
                                    | HardeningProbe::IndependentCommitAndShutdownDeadlines
                                    | HardeningProbe::ExternalSignerResignPreservesDeadline
                                    | HardeningProbe::CrossAssetForceCloseMppSettlement
                            )
                    ) {
                    Some(TowerMode::BuiltIn)
                } else if matches!(
                    scenario,
                    Scenario::HardeningProbe(
                        HardeningProbe::OfferCollisionWatchtower
                            | HardeningProbe::UpstreamForceClosePreimageRelay
                            | HardeningProbe::CoopCloseReorgPreservesWatch
                            | HardeningProbe::SingleCloseNotificationOnDualObservation
                            | HardeningProbe::ActorlessCloseWatchtowerLeak
                    )
                ) {
                    Some(TowerMode::External)
                } else if topology.is_some() {
                    Some(swarm_tower_mode(seed))
                } else {
                    matches!(
                        scenario,
                        Scenario::WatchtowerSettlement | Scenario::WatchtowerSuperseded
                    )
                    .then_some(if seed.is_multiple_of(2) {
                        TowerMode::BuiltIn
                    } else {
                        TowerMode::External
                    })
                };
                let lsp_multi_wallet = random_has_lsp
                    || matches!(
                        scenario,
                        Scenario::LspRpcAndBufferDos
                            | Scenario::LspAdversarialExhaustion
                            | Scenario::LspCrossTenantDeliveryIsolation
                            | Scenario::LspActiveTenantLruEviction
                            | Scenario::RpcWatchtowerNotifySpoofing
                    );
                let lsp = has_lsp.then(|| {
                    let lsp_node = if let Some(topo) = topology.as_ref() {
                        topo.lsp_node(seed)
                    } else {
                        1
                    };
                    let mut config = Driver::lsp_config_for_scenario();
                    if lsp_multi_wallet {
                        // 3 wallets competing for 2 active tenant slots exercises capacity-bound
                        // eviction and cold/hot runtime churn.
                        config.max_active_tenants = 2;
                    }
                    if matches!(scenario, Scenario::LspEvictionStartFailure) {
                        // 2 wallets competing for 1 active tenant slot exercises eviction followed
                        // by replacement startup failure.
                        config.max_active_tenants = 1;
                    }
                    if matches!(scenario, Scenario::LspRpcAndBufferDos) {
                        // Tight TTL and quotas force real natural Biscuit expiry, proactive SDK
                        // refresh, deferred delivery cap rejection, and watchtower quota hits.
                        config.token_ttl_secs = 60;
                        config.max_pending_deliveries_per_tenant = 8;
                        config.max_pending_deliveries = 16;
                        config.max_watch_channels_per_tenant = 2;
                        config.max_watch_channels = 8;
                        config.max_watch_preimages_per_tenant = 4;
                        config.max_watch_preimages = 16;
                    }
                    LspSetup {
                        lsp_node,
                        wallet_count: if matches!(scenario, Scenario::LspEvictionStartFailure) {
                            2
                        } else if lsp_multi_wallet {
                            3
                        } else {
                            1
                        },
                        tenant_liquidity: FUNDING_AMOUNT,
                        config,
                    }
                });
                let shared_watchtower = (topology.is_some()
                    && tower_mode == Some(TowerMode::External)
                    && swarm_shared_external_watchtower(seed))
                .then_some(0);
                let options = HarnessOptions {
                    duration,
                    // Continuous reconnects, high-concurrency Swarm tiers, and DoS floods need
                    // headroom in Turmoil's TCP queue.
                    tcp_capacity: if matches!(
                        scenario,
                        Scenario::PeerProtocolDosAndFlood
                            | Scenario::LspRpcAndBufferDos
                            | Scenario::AdversarialExhaustionAndRaces
                            | Scenario::NetworkTypesSecurityRegressions
                            | Scenario::LspAdversarialExhaustion
                            | Scenario::ProtocolStateMachineFuzz
                    ) {
                        Some(1024)
                    } else if matches!(
                        scenario,
                        Scenario::Random {
                            fault_policy: RandomFaultPolicy::Continuous,
                            ..
                        }
                    ) {
                        Some(swarm::random::ConcurrencyTier::from_seed(seed).tcp_capacity())
                    } else {
                        (continuous || has_lsp).then_some(512)
                    },
                    tower_mode,
                    // A peer that misses the terminal abort frame follows its funding timer.
                    funding_timeout_seconds: match scenario {
                        Scenario::ChannelIdRewrite { .. } | Scenario::ParallelFundingCleanup => {
                            Some(1)
                        }
                        Scenario::Random {
                            fault_policy: RandomFaultPolicy::Continuous,
                            ..
                        } => Some(10),
                        // Match the pending-offer deadline checked by the Swarm lifecycle oracle.
                        Scenario::Random { .. } => Some(300),
                        _ => None,
                    },
                    store_channel_cache_capacity: matches!(scenario, Scenario::SubsystemSuite)
                        .then_some(0),
                    disk_backed_storage: matches!(scenario, Scenario::SubsystemSuite),
                    diversify_node_config: topology.is_some(),
                    lsp,
                };
                let mut runtime = if shared_watchtower.is_some() {
                    Harness::new_with_shared_watchtower(
                        seed,
                        directory.path(),
                        trace.clone(),
                        edges,
                        options,
                        shared_watchtower,
                    )?
                } else {
                    Harness::new(seed, directory.path(), trace.clone(), edges, options)?
                };
                if matches!(
                    scenario,
                    Scenario::Random {
                        fault_policy: RandomFaultPolicy::Continuous,
                        ..
                    }
                ) {
                    let denominator = match FaultProfile::from_seed(seed) {
                        FaultProfile::WatchtowerHostile | FaultProfile::ChainReorgStress => 2,
                        _ => 5,
                    };
                    if domain_rng(seed, b"rbfretry").random_ratio(1, denominator) {
                        runtime.chain.enable_watchtower_rbf_probe();
                    }
                }
                error_oracle.register_secrets(&runtime.secrets);
                let mut driver = Driver {
                    runtime,
                    chaos: None,
                    coverage: coverage.clone(),
                };
                if let Some(server) = shared_watchtower {
                    driver.coverage.hit("swarm_shared_external_watchtower");
                    driver.runtime.note(format_args!(
                        "shared external watchtower enabled server={server}"
                    ));
                }
                driver.runtime.note(format_args!(
                    "fiber={} seed={seed} scenario={scenario:?}",
                    fnn::get_git_version()
                ));
                let scenario_result = match scenario {
                    Scenario::WatchtowerSettlement => driver.watchtower_settlement(),
                    Scenario::WatchtowerSuperseded => driver.watchtower_superseded(),
                    Scenario::Faults => driver.faults(),
                    Scenario::Multihop => driver.multihop(),
                    Scenario::Mpp => driver.mpp(seed),
                    Scenario::Swarm => driver.swarm(seed, edges),
                    Scenario::Random {
                        payments,
                        phases,
                        fault_policy,
                        lsp,
                    } => driver.random(
                        seed,
                        topology.as_ref().expect("random topology"),
                        payments,
                        phases,
                        fault_policy,
                        lsp,
                    ),
                    Scenario::FundingAbortRecovery => driver.funding_abort_recovery(),
                    Scenario::FundingSignatureReplay => driver.funding_signature_replay(),
                    Scenario::ChannelIdRewrite { after_commit } => {
                        driver.channel_id_rewrite(after_commit)
                    }
                    Scenario::ParallelFundingCleanup => {
                        driver.parallel_funding_fixture(funding::BatchFault::AbortCleanup(1))
                    }
                    Scenario::ParallelFunding { mixed } => {
                        driver.parallel_funding_fixture(if mixed {
                            funding::BatchFault::DropUpdate(1)
                        } else {
                            funding::BatchFault::None
                        })
                    }
                    Scenario::LspOfflineDelivery => driver.lsp_offline_delivery(),
                    Scenario::LspSignerFaults => driver.lsp_signer_faults(),
                    Scenario::SinglePathDoublePay => driver.single_path_double_pay(),
                    Scenario::LspSignerAdversarial => driver.lsp_signer_adversarial(),
                    Scenario::ForceCloseAdversarial => driver.force_close_adversarial(),
                    Scenario::UdtMultihop => driver.udt_multihop(seed),
                    Scenario::LivenessHangAndAutoForceClose => {
                        driver.liveness_hang_and_auto_force_close()
                    }
                    Scenario::SdkPermanentRefusalAndEscape => {
                        driver.sdk_permanent_refusal_and_escape()
                    }
                    Scenario::ShutdownEscalationAndRace => driver.shutdown_escalation_and_race(),
                    Scenario::PeerProtocolDosAndFlood => driver.peer_protocol_dos_and_flood(),
                    Scenario::GossipNetSecurityRegressions => {
                        driver.gossip_net_security_regressions()
                    }
                    Scenario::NetworkTypesSecurityRegressions => {
                        driver.network_types_security_regressions()
                    }
                    Scenario::LspRpcAndBufferDos => driver.lsp_rpc_and_buffer_dos(),
                    Scenario::ByzantineStaleAndTamper => driver.byzantine_stale_and_tamper(),
                    Scenario::AdversarialExhaustionAndRaces => {
                        driver.adversarial_exhaustion_and_races()
                    }
                    Scenario::LspAdversarialExhaustion => driver.lsp_adversarial_exhaustion(),
                    Scenario::ProtocolStateMachineFuzz => driver.protocol_state_machine_fuzz(seed),
                    Scenario::HardeningProbe(probe) => driver.run_hardening_probe(probe),
                    Scenario::SubsystemSuite => driver.subsystem_suite(seed),
                    Scenario::HistoricalP0Regressions => driver.historical_p0_regressions(),
                    Scenario::LspCrossTenantDeliveryIsolation => {
                        driver.lsp_cross_tenant_delivery_isolation()
                    }
                    Scenario::LspActiveTenantLruEviction => driver.lsp_active_tenant_lru_eviction(),
                    Scenario::RpcWatchtowerNotifySpoofing => {
                        driver.rpc_watchtower_notify_spoofing()
                    }
                    Scenario::WatchtowerTerminalSweepPendingHtlc => {
                        driver.watchtower_terminal_sweep_pending_htlc()
                    }
                    Scenario::WatchtowerCombinedTerminalWitness => {
                        driver.watchtower_combined_terminal_witness()
                    }
                    Scenario::CchZeroCltvLimit => driver.cch_zero_cltv_limit(),
                    Scenario::CchPaymentSourceIsolation => driver.cch_payment_source_isolation(),
                    Scenario::CchTrackerStarvationAndReceiveNonblocking => {
                        driver.cch_tracker_starvation_and_receive_nonblocking()
                    }
                    Scenario::AmountlessMppPartialOnchain => {
                        driver.amountless_mpp_partial_onchain()
                    }
                    Scenario::HoldExpirySplitWriteCrash => driver.hold_expiry_split_write_crash(),
                    Scenario::CchRestartAcceptedEviction => driver.cch_restart_accepted_eviction(),
                    Scenario::CchSendBtcForceCloseReorg => {
                        driver.cch_send_btc_force_close_reorg(seed)
                    }
                    Scenario::GossipStaleSpentAnnouncement => {
                        driver.gossip_stale_spent_announcement()
                    }
                    Scenario::LspEvictionStartFailure => driver.lsp_eviction_start_failure(),
                    Scenario::OnchainWatchtowerReorgResweep => {
                        driver.onchain_watchtower_reorg_resweep()
                    }
                    Scenario::OnchainTimeoutPreimageRace => driver.onchain_timeout_preimage_race(),
                    Scenario::WriteBoundarySweep => driver.write_boundary_sweep(seed),
                    Scenario::Pr1904TlcSlotRouting => driver.pr_1904_tlc_slot_routing(),
                    Scenario::Pr1888PrivateAddrGossip => driver.pr_1888_private_addr_gossip(),
                    Scenario::Pr1893ListChannelsRemovedTlc => {
                        driver.pr_1893_list_channels_removed_tlc()
                    }
                    Scenario::Pr1830ReviewHardening => driver.pr_1830_review_hardening(),
                    Scenario::Pr1831ReviewHardening => driver.pr_1831_review_hardening(),
                    Scenario::Pr1827AndDraftFixes => driver.pr_1827_and_draft_fixes(),
                    Scenario::ExtremeHighDensityHtlcForceClose => {
                        driver.extreme_high_density_htlc_force_close(seed)
                    }
                    Scenario::ExtremeDeepReorgMultiChannel => {
                        driver.extreme_deep_reorg_multi_channel(seed)
                    }
                    Scenario::ExtremeCascadeForceCloseSplitBrainRbf => {
                        driver.extreme_cascade_force_close_split_brain_rbf(seed)
                    }
                    Scenario::ExtremeClockSkewEclipseConflictingRpc => {
                        driver.extreme_clock_skew_eclipse_conflicting_rpc(seed)
                    }
                    Scenario::Pr1767ConcurrentOverpayHold => {
                        driver.pr_1767_concurrent_overpay_hold()
                    }
                    Scenario::Pr1900MppRestartFirstHop => driver.pr_1900_mpp_restart_first_hop(),
                    Scenario::Pr1532InvalidChannelMsgBan => {
                        driver.pr_1532_invalid_channel_msg_ban()
                    }
                    Scenario::Pr1851PrematurePartySettlement => {
                        driver.pr_1851_premature_party_settlement()
                    }
                    Scenario::CrashBeforeAck | Scenario::TwoNodeFaults => {
                        let channel = driver.open_channel()?;
                        match scenario {
                            Scenario::CrashBeforeAck => driver.crash_before_ack(&channel),
                            _ => driver.two_node_faults(&channel, seed),
                        }
                        .with_context(|| {
                            format!("channel state: {:?}", driver.channel_summary(&channel))
                        })
                    }
                };
                scenario_result?;
                driver.drain_external_watchtowers()?;
                if !matches!(
                    scenario,
                    Scenario::ProtocolStateMachineFuzz | Scenario::HardeningProbe(_)
                ) {
                    crate::oracle::LivenessOracle::audit_universal(&driver.runtime)?;
                }
                if let Err(err) = crate::oracle::StorageIntegrityOracle::audit(&driver.runtime) {
                    driver
                        .coverage
                        .record_never_violation("never:storage_integrity_violation");
                    return Err(err);
                }
                if let Err(err) = crate::oracle::WatchtowerWatchSetOracle::audit(&driver.runtime) {
                    driver
                        .coverage
                        .record_never_violation("never:watchtower_watch_set_missing");
                    return Err(err);
                }
                if let Err(err) =
                    crate::oracle::ChannelCloseNotificationOracle::audit(&driver.runtime)
                {
                    driver
                        .coverage
                        .record_never_violation("never:duplicate_channel_closed_event");
                    return Err(err);
                }
                if let Err(err) = crate::oracle::OpeningRecordOracle::audit(&driver.runtime) {
                    driver
                        .coverage
                        .record_never_violation("never:stale_opening_record");
                    return Err(err);
                }
                if let Err(err) =
                    crate::oracle::HoldDeadlinePreservationOracle::audit(&driver.runtime)
                {
                    driver
                        .coverage
                        .record_never_violation("never:hold_deadline_regression");
                    return Err(err);
                }
                crate::oracle::ResourceLifecycleOracle::check_duplicate_hold_timers(
                    &driver.coverage,
                )?;
                if !matches!(scenario, Scenario::ProtocolStateMachineFuzz) {
                    if let Err(err) = crate::oracle::OnionErrorOracle::audit(&driver.runtime) {
                        driver
                            .coverage
                            .record_never_violation("never:onion_error_violation");
                        return Err(err);
                    }
                }
                error_oracle.audit_secret_hygiene(
                    &driver.runtime,
                    &trace.borrow(),
                    &driver.coverage,
                )?;
                disk_fault_hit_cell.set(
                    driver
                        .runtime
                        .disks
                        .iter()
                        .chain(driver.runtime.watchtower_disks.iter())
                        .any(|disk| disk.fatal_fault_hits() > 0),
                );
                *state_digest_cell.borrow_mut() =
                    crate::oracle::compute_state_digest(&driver.runtime);
                Ok(())
            })
        });
        run_result?;
        error_oracle.check(disk_fault_hit_cell.get(), &coverage)?;
        Ok(())
    });
    result.with_context(|| trace.borrow().join("\n"))?;
    let trace_lines = trace.take();
    let trace_digest = crate::oracle::digest_lines(&trace_lines);
    let report = crate::oracle::RunReport {
        scenario: format!("{scenario:?}"),
        seed,
        trace_digest,
        state_digest: state_digest_cell.into_inner(),
        faults: coverage.fault_entries(),
        coverage: coverage.snapshot_hits(),
        never_gates: coverage.snapshot_never_gates(),
    };
    Ok(crate::oracle::RunOutput {
        trace: trace_lines,
        report,
    })
}

fn virtual_time() -> Option<u64> {
    let base_ms = unskewed_virtual_time_ms();
    let skew_ms = tokio::runtime::Handle::try_current()
        .ok()
        .and_then(|handle| RUNTIME_NODE_MAP.with_borrow(|map| map.get(&handle.id()).copied()))
        .and_then(|node| NODE_CLOCK_SKEW_MS.with_borrow(|skews| skews.get(&node).copied()))
        .unwrap_or(0);
    Some(base_ms.saturating_add_signed(skew_ms))
}

struct Driver {
    runtime: Harness,
    chaos: Option<faults::Chaos>,
    coverage: crate::oracle::CoverageTracker,
}

impl Driver {
    fn clock_ms(&self) -> u64 {
        (EPOCH + self.runtime.elapsed())
            .as_millis()
            .try_into()
            .unwrap_or(u64::MAX)
            .saturating_add_signed(CLOCK_OFFSET_MS.get())
    }

    #[allow(dead_code)]
    fn set_node_clock_skew(&self, node: usize, skew_ms: i64) {
        NODE_CLOCK_SKEW_MS.with_borrow_mut(|skews| {
            if skew_ms == 0 {
                skews.remove(&node);
            } else {
                skews.insert(node, skew_ms);
            }
        });
        self.runtime.note(format_args!(
            "set node {} clock skew={skew_ms}ms",
            crate::host::NAMES[node]
        ));
    }

    #[allow(dead_code)]
    fn clear_node_clock_skews(&self) {
        NODE_CLOCK_SKEW_MS.with_borrow_mut(BTreeMap::clear);
    }

    fn drain_external_watchtowers(&mut self) -> Result<()> {
        let has_external = self.runtime.watchtowers.as_ref().is_some_and(|towers| {
            towers
                .iter()
                .any(|tower| tower.mode == TowerMode::External && *tower.enabled.borrow())
        });
        if !has_external {
            return Ok(());
        }
        self.until("external watchtower RPC queues drained", |s| {
            let drained =
                s.runtime
                    .watchtowers
                    .as_ref()
                    .map(|towers| {
                        towers.iter().enumerate().take(s.runtime.peers.len()).all(
                            |(node, tower)| {
                                !s.runtime.node_available(node)
                                    || tower.mode != TowerMode::External
                                    || !*tower.enabled.borrow()
                                    || tower.pending_forwards() == 0
                            },
                        )
                    })
                    .unwrap_or(true);
            Ok(drained.then_some(()))
        })
    }

    fn advance_clock_past(&self, deadline: u64) {
        let delta = deadline
            .saturating_add(1_000)
            .saturating_sub(self.clock_ms());
        CLOCK_OFFSET_MS.set(
            CLOCK_OFFSET_MS
                .get()
                .saturating_add(i64::try_from(delta).unwrap_or(i64::MAX)),
        );
        self.runtime.note(format_args!(
            "advance virtual Unix clock by {delta}ms for on-chain TLC expiry={deadline}"
        ));
    }

    #[allow(dead_code)]
    fn advance_clock_by(&self, delta_ms: u64) {
        CLOCK_OFFSET_MS.set(
            CLOCK_OFFSET_MS
                .get()
                .saturating_add(i64::try_from(delta_ms).unwrap_or(i64::MAX)),
        );
        self.runtime.note(format_args!(
            "advance virtual Unix clock by {delta_ms}ms (now={})",
            self.clock_ms()
        ));
    }

    #[allow(dead_code)]
    fn step_clock_backward_by(&self, delta_ms: u64) {
        let delta = i64::try_from(delta_ms).unwrap_or(i64::MAX);
        CLOCK_OFFSET_MS.set(CLOCK_OFFSET_MS.get().saturating_sub(delta));
        self.runtime.note(format_args!(
            "step virtual Unix clock backward by {delta_ms}ms (now={})",
            self.clock_ms()
        ));
    }

    #[allow(dead_code)]
    fn trigger_channel_maintenance(&self, nodes: impl IntoIterator<Item = usize>) -> Result<()> {
        let slots = self.runtime.nodes.borrow();
        for node in nodes {
            if let Some(live) = slots.get(node).and_then(|s| s.node.as_ref()) {
                crate::host::send(
                    &live.actor,
                    fnn::fiber::NetworkActorMessage::new_command(FiberActorCommand::CheckChannels),
                )?;
            }
        }
        Ok(())
    }

    fn arm_in_wave_chain_faults(&mut self, seed: u64, node_count: usize, stop: Duration) {
        let scheduler = InWaveChainFaultScheduler::new(
            seed,
            node_count,
            self.is_shared_external_watchtower(),
            self.runtime.elapsed(),
            stop,
        );
        IN_WAVE_CHAIN_FAULTS.with_borrow_mut(|slot| {
            *slot = scheduler;
        });
    }

    fn clear_in_wave_chain_faults(&mut self) {
        IN_WAVE_CHAIN_FAULTS.with_borrow_mut(|slot| {
            if let Some(mut scheduler) = slot.take() {
                scheduler.heal_all(&self.runtime);
            }
        });
    }

    fn step(&mut self) -> Result<()> {
        if let Some(mut chaos) = self.chaos.take() {
            let result = chaos.advance(&mut self.runtime, &self.coverage);
            self.chaos = Some(chaos);
            result?;
        }
        IN_WAVE_CHAIN_FAULTS.with_borrow_mut(|slot| {
            if let Some(scheduler) = slot.as_mut() {
                scheduler.advance_before_step(&self.runtime);
            }
        });
        let res = self.runtime.step();
        DRIVER_ELAPSED_MS.set(self.runtime.elapsed().as_millis() as u64);
        if res.is_ok() {
            IN_WAVE_CHAIN_FAULTS.with_borrow_mut(|slot| {
                if let Some(scheduler) = slot.as_mut() {
                    scheduler.observe_after_step(&self.runtime, &self.coverage);
                }
            });
        }
        res
    }

    fn until<T>(
        &mut self,
        description: &str,
        mut observe: impl FnMut(&Self) -> Result<Option<T>>,
    ) -> Result<T> {
        for _ in 0..PHASE_TICKS {
            if let Some(value) = observe(self)? {
                return Ok(value);
            }
            self.step()?;
        }
        bail!("timed out waiting for {description}");
    }

    fn reply<T>(
        &mut self,
        description: &str,
        mut receiver: oneshot::Receiver<Result<T, String>>,
    ) -> Result<T> {
        self.until(description, |_| {
            receive(&mut receiver)?
                .transpose()
                .map_err(|error| anyhow!(error))
        })
        .with_context(|| format!("{description} failed"))
    }

    fn wait_online(&mut self, a: usize, b: usize, channel: &Hash256) -> Result<()> {
        self.until("both channel endpoints online", |s| {
            Ok(s.runtime.channel_online(a, b, channel).then_some(()))
        })
    }

    fn pay(&mut self, from: usize, command: SendPaymentCommand) -> Result<Hash256> {
        let reply = self
            .runtime
            .request(from, |reply| FiberActorCommand::SendPayment(command, reply))?;
        Ok(self.reply("send payment", reply)?.payment_hash)
    }

    fn wait_payment_actor(&mut self, from: usize) -> Result<()> {
        let cleanup_deadline = self.runtime.elapsed() + TICK * PHASE_TICKS as u32;
        loop {
            let reply = self
                .runtime
                .request(from, FiberActorCommand::GetInflightPaymentCount)?;
            let count = self.reply("payment actor cleanup", reply)?;
            if count == 0 {
                break;
            }
            ensure!(
                self.runtime.elapsed() < cleanup_deadline,
                "payment actor still active on {} (count={count})",
                crate::host::NAMES[from]
            );
        }
        Ok(())
    }
}

fn receive<T>(reply: &mut oneshot::Receiver<T>) -> Result<Option<T>> {
    match reply.try_recv() {
        Ok(message) => Ok(Some(message)),
        Err(oneshot::error::TryRecvError::Empty) => Ok(None),
        Err(error) => Err(error.into()),
    }
}
