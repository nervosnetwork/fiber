use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use anyhow::{anyhow, bail, ensure, Context, Result};
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{FiberActorCommand, Hash256};
use fnn::simulation;
use rand::Rng;
use tokio::sync::oneshot;

use crate::clock::NodeSimClock;
use crate::harness::{Harness, HarnessOptions, LspSetup, EPOCH, TICK};
use crate::host::{Trace, TraceMode};
use crate::prng::SimPrng;
use crate::tower::TowerMode;

pub use self::faults::{with_fault_profile_override, FaultProfile};
pub(crate) use self::faults::current_fault_profile_override;
pub use self::swarm::{
    with_probe_budget, ProbeBudget, ProbeBudgetScheduler, TAIL_PROBE_SCHEDULED_PREFIX,
};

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
pub(crate) mod swarm;
mod two_node;
mod udt;
mod write_boundary;

const PHASE_TICKS: usize = 6_000;

fn domain_rng(seed: u64, domain: &[u8; 8]) -> SimPrng {
    let label = std::str::from_utf8(domain).unwrap_or("domain");
    SimPrng::from_seed(seed).fork(label)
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

thread_local! {
    static CLOCK_OFFSET_MS: Cell<i64> = const { Cell::new(0) };
    static DRIVER_ELAPSED_MS: Cell<u64> = const { Cell::new(0) };
    static RUNTIME_NODE_MAP: RefCell<HashMap<tokio::runtime::Id, usize>> = RefCell::new(HashMap::new());
    static NODE_CLOCKS: RefCell<BTreeMap<usize, NodeSimClock>> = const { RefCell::new(BTreeMap::new()) };
    static TRACE_MODE_OVERRIDE: Cell<TraceMode> = const { Cell::new(TraceMode::Full) };
}

/// Run `f` with a specific [`TraceMode`] (`Full`, `Short`, or `Digest`) active for all
/// `run_with_report` / `run_coverage_fixture` invocations on the current thread.
pub fn with_trace_mode<R>(mode: TraceMode, f: impl FnOnce() -> R) -> R {
    struct Guard(TraceMode);
    impl Drop for Guard {
        fn drop(&mut self) {
            TRACE_MODE_OVERRIDE.set(self.0);
        }
    }
    let prev = TRACE_MODE_OVERRIDE.replace(mode);
    let _guard = Guard(prev);
    f()
}

pub(crate) fn current_trace_mode() -> TraceMode {
    TRACE_MODE_OVERRIDE.get()
}

/// Associate the active Turmoil host Tokio runtime with node `index` so per-node continuous
/// clock models (`NodeSimClock`) AND per-node isolated `SimRng` streams apply automatically to
/// all `fnn::now_timestamp_as_millis_u64()`, `system_time_now()`, and `simulation::with_random()`
/// calls on that node.
pub(crate) fn register_host_runtime(node: usize) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let id = handle.id();
        RUNTIME_NODE_MAP.with_borrow_mut(|map| {
            map.insert(id, node);
        });
        fnn::simulation::register_runtime_rng_slot(id, node as u64);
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
    let trace = Trace::with_mode(current_trace_mode());
    let coverage = crate::oracle::CoverageTracker::default();
    coverage.register_default_never_gates();
    let state_digest_cell = std::cell::RefCell::new(String::new());
    let cluster_dump_cell = std::cell::RefCell::new(String::new());
    let disk_fault_hit_cell = std::cell::Cell::new(0u16);
    let run_body = || {
        crate::oracle::with_error_oracle(|error_oracle| {
            let run_result = simulation::run(seed ^ 0x0066_6962_6572, virtual_time, || {
            fiber_lsp_sdk::with_simulation_rng(simulation::fill_random, || {
                fiber_lsp_sdk::with_simulation_musig2_audit(
                    simulation::record_musig2_partial_sign,
                    || {
                struct ResetClock;
                impl Drop for ResetClock {
                    fn drop(&mut self) {
                        CLOCK_OFFSET_MS.set(0);
                        DRIVER_ELAPSED_MS.set(0);
                        RUNTIME_NODE_MAP.with_borrow_mut(HashMap::clear);
                        NODE_CLOCKS.with_borrow_mut(BTreeMap::clear);
                    }
                }
                CLOCK_OFFSET_MS.set(0);
                DRIVER_ELAPSED_MS.set(0);
                RUNTIME_NODE_MAP.with_borrow_mut(HashMap::clear);
                NODE_CLOCKS.with_borrow_mut(BTreeMap::clear);
                let _clock = ResetClock;
                let directory = tempfile::tempdir()?;
                let swarm_config = if let Scenario::Random {
                    payments, phases, ..
                } = scenario
                {
                    ensure!(
                        phases > 0 && phases <= payments,
                        "random requires 1 <= phases <= payments"
                    );
                    // Never change topology family or Groce weights under `shrink::is_filtered()`:
                    // shrinking must reproduce the exact same `SwarmConfig` as the failing run.
                    Some(swarm::SwarmConfig::from_seed(
                        seed,
                        EPOCH.as_millis() as u64,
                        false,
                    ))
                } else {
                    None
                };
                let topology = swarm_config.as_ref().map(|cfg| {
                    swarm::random::Topology::generate_with_family(seed, cfg.topology_family)
                });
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
                    if let Some(scfg) = swarm_config.as_ref() {
                        config.max_active_tenants = scfg.lsp_max_active_tenants;
                        config.token_ttl_secs = scfg.lsp_token_ttl_secs;
                        config.max_watch_channels_per_tenant =
                            scfg.lsp_max_watch_channels_per_tenant;
                    } else if lsp_multi_wallet {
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
                        } else if let Some(scfg) = swarm_config.as_ref().filter(|_| random_has_lsp)
                        {
                            (scfg.lsp_max_active_tenants + 1).min(crate::lsp::WALLET_HOSTS.len())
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
                    min_message_latency: swarm_config
                        .as_ref()
                        .map(|c| Duration::from_millis(c.wan_min_latency_ms)),
                    max_message_latency: swarm_config
                        .as_ref()
                        .map(|c| Duration::from_millis(c.wan_max_latency_ms)),
                    tower_mode,
                    // A peer that misses the terminal abort frame follows its funding timer.
                    funding_timeout_seconds: match scenario {
                        Scenario::ChannelIdRewrite { .. } | Scenario::ParallelFundingCleanup => {
                            Some(1)
                        }
                        Scenario::Random {
                            fault_policy: RandomFaultPolicy::Continuous,
                            ..
                        } => swarm_config
                            .as_ref()
                            .map(|c| c.funding_timeout_seconds)
                            .or(Some(10)),
                        // Match the pending-offer deadline checked by the Swarm lifecycle oracle.
                        Scenario::Random { .. } => Some(300),
                        _ => None,
                    },
                    store_channel_cache_capacity: if matches!(scenario, Scenario::SubsystemSuite) {
                        Some(0)
                    } else {
                        swarm_config
                            .as_ref()
                            .map(|c| c.store_channel_cache_capacity)
                    },
                    disk_backed_storage: matches!(scenario, Scenario::SubsystemSuite),
                    diversify_node_config: topology.is_some(),
                    fiber_overrides: swarm_config.as_ref().map(|c| c.fiber_overrides),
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
                trace.register_secrets(&runtime.secrets);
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
                let exec_result: Result<()> = (|| {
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
                        swarm_config.as_ref().expect("swarm config"),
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
                    if let Err(err) =
                        crate::oracle::LivenessOracle::audit_universal(&driver.runtime)
                    {
                        if err.to_string().contains("payment_hold_tlc") {
                            driver
                                .coverage
                                .record_never_violation("never:orphan_hold_tlc_row");
                        }
                        return Err(err);
                    }
                    if let Err(err) =
                        crate::oracle::UniversalPaymentAndRelayOracle::audit(&driver.runtime)
                    {
                        driver
                            .coverage
                            .record_never_violation("never:balance_conservation_violation");
                        return Err(err);
                    }
                    crate::oracle::PublicChannelSymmetryOracle::audit(&driver.runtime)?;
                    crate::oracle::GossipConvergenceOracle::audit(&driver.runtime)?;
                    crate::oracle::HostedChannelConservationOracle::audit_universal(
                        &driver.runtime,
                        &driver.coverage,
                    )?;
                }
                if let Err(err) = crate::oracle::OnChainConservationOracle::audit(&driver.runtime) {
                    driver
                        .coverage
                        .record_never_violation("never:balance_conservation_violation");
                    return Err(err);
                }
                crate::oracle::AnnouncementReplayOracle::audit(&driver.runtime)?;
                if let Err(err) = crate::oracle::StorageIntegrityOracle::audit(&driver.runtime) {
                    driver
                        .coverage
                        .record_never_violation("never:storage_integrity_violation");
                    if err.to_string().contains("orphan payment_hold_tlc") {
                        driver
                            .coverage
                            .record_never_violation("never:orphan_hold_tlc_row");
                    }
                    return Err(err);
                }
                if let Err(err) = crate::oracle::WatchtowerWatchSetOracle::audit(&driver.runtime) {
                    driver
                        .coverage
                        .record_never_violation("never:watchtower_watch_set_missing");
                    return Err(err);
                }
                crate::oracle::FailedOpAtomicityOracle::audit(&driver.runtime, &driver.coverage)?;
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
                crate::oracle::ResourceLifecycleOracle::audit_closed_channels(
                    &driver.runtime,
                    &driver.coverage,
                )?;
                crate::oracle::ResourceLifecycleOracle::check_duplicate_hold_timers(
                    &driver.coverage,
                )?;
                crate::oracle::HotPathWorkBudgetOracle::audit(
                    &driver.runtime,
                    &driver.coverage,
                )?;
                crate::oracle::CrossModuleContractOracle::audit(
                    &driver.runtime,
                    &driver.coverage,
                )?;
                if !matches!(
                    scenario,
                    Scenario::ProtocolStateMachineFuzz | Scenario::HardeningProbe(_)
                ) {
                    crate::oracle::ResourceLifecycleOracle::audit_payment_resources(
                        &driver.runtime,
                        &driver.coverage,
                    )?;
                }
                if !matches!(scenario, Scenario::ProtocolStateMachineFuzz) {
                    if let Err(err) = crate::oracle::OnionErrorOracle::audit(&driver.runtime) {
                        driver
                            .coverage
                            .record_never_violation("never:onion_error_violation");
                        return Err(err);
                    }
                }
                if let Err(err) = driver.runtime.audit_shadow_model_now() {
                    driver
                        .coverage
                        .record_never_violation("never:monotonicity_regression");
                    return Err(err);
                }
                let shadow_checks = driver.runtime.shadow.borrow().transitions_checked();
                if shadow_checks > 0 {
                    driver
                        .coverage
                        .hit_n("shadow_model_transitions_audited", shadow_checks);
                }
                error_oracle.audit_secret_hygiene(
                    &driver.runtime,
                    &trace,
                    &driver.coverage,
                )?;
                let prod_nonce_reuses = fnn::simulation::musig2_nonce_reuses();
                if !prod_nonce_reuses.is_empty() {
                    driver
                        .coverage
                        .record_never_violation("never:musig2_nonce_reuse");
                    anyhow::bail!(
                        "MuSig2NonceOracle: production signer reused MuSig2 pubnonce across distinct messages: {prod_nonce_reuses:?}"
                    );
                }
                for (wallet_idx, wallet) in driver.runtime.wallets.borrow().iter().enumerate() {
                    if let Some(msg) = &wallet.fatal_nonce_reuse {
                        driver
                            .coverage
                            .record_never_violation("never:musig2_nonce_reuse");
                        anyhow::bail!(
                            "MuSig2NonceOracle: hosted SDK wallet {wallet_idx} detected fatal nonce reuse: {msg}",
                        );
                    }
                }
                disk_fault_hit_cell.set(
                    driver
                        .runtime
                        .disks
                        .iter()
                        .chain(driver.runtime.watchtower_disks.iter())
                        .fold(0u16, |mask, disk| mask | disk.hit_fault_mask()),
                );
                for (mark, count) in fnn::simulation::snapshot_marks() {
                    if count > 0 {
                        driver.coverage.hit_n(format!("prod:{mark}"), count);
                    }
                }
                *state_digest_cell.borrow_mut() =
                    crate::oracle::compute_state_digest(&driver.runtime);
                Ok(())
                })();
                if let Err(err) = &exec_result {
                    if err.to_string().contains("ShadowModel:") {
                        driver
                            .coverage
                            .record_never_violation("never:monotonicity_regression");
                    }
                    *cluster_dump_cell.borrow_mut() = driver.runtime.dump_cluster_table();
                }
                exec_result
                    },
                )
            })
        });
        run_result?;
        error_oracle.check(disk_fault_hit_cell.get(), &coverage)?;
        Ok(())
        })
    };
    let result: Result<()> = if matches!(scenario, Scenario::SubsystemSuite) {
        run_body()
    } else {
        crate::sqlite_vfs::with_ephemeral_mem_vfs(run_body)
    };
    result.with_context(|| {
        let dump = cluster_dump_cell.borrow();
        let tail = trace.tail_text(256);
        if dump.is_empty() {
            tail
        } else {
            format!("{dump}{tail}")
        }
    })?;
    let trace_digest = trace.finalize_digest();
    let trace_lines = trace.take_lines();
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
        .and_then(|node| {
            NODE_CLOCKS.with_borrow(|clocks| clocks.get(&node).map(|c| c.skew_at(base_ms)))
        })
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
    fn has_continuous_node_clock(&self, node: usize) -> bool {
        NODE_CLOCKS.with_borrow(|clocks| {
            clocks
                .get(&node)
                .is_some_and(|clk| !matches!(clk, NodeSimClock::Offset(_)))
        })
    }

    fn set_node_clock(&self, node: usize, clock: NodeSimClock) {
        NODE_CLOCKS.with_borrow_mut(|clocks| {
            if clock == NodeSimClock::Offset(0) {
                clocks.remove(&node);
            } else {
                clocks.insert(node, clock);
            }
        });
        self.runtime.note(format_args!(
            "set node {} clock model={clock:?}",
            crate::host::NAMES[node]
        ));
    }

    #[allow(dead_code)]
    fn set_node_clock_skew(&self, node: usize, skew_ms: i64) {
        NODE_CLOCKS.with_borrow_mut(|clocks| {
            if skew_ms == 0 {
                clocks.remove(&node);
            } else {
                clocks.insert(node, NodeSimClock::Offset(skew_ms));
            }
        });
        self.runtime.note(format_args!(
            "set node {} clock skew={skew_ms}ms",
            crate::host::NAMES[node]
        ));
    }

    #[allow(dead_code)]
    fn clear_node_clock_skews(&self) {
        NODE_CLOCKS.with_borrow_mut(BTreeMap::clear);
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
        let pending_snapshot = |runtime: &Harness| -> (usize, Vec<(&'static str, usize)>) {
            let mut total = 0usize;
            let mut per_node = Vec::new();
            if let Some(towers) = runtime.watchtowers.as_ref() {
                for (node, tower) in towers.iter().enumerate().take(runtime.peers.len()) {
                    if !runtime.node_available(node)
                        || tower.mode != TowerMode::External
                        || !*tower.enabled.borrow()
                    {
                        continue;
                    }
                    let count = tower.pending_forwards();
                    if count > 0 {
                        total += count;
                        per_node.push((crate::host::NAMES[node], count));
                    }
                }
            }
            (total, per_node)
        };
        let (mut best_pending, _) = pending_snapshot(&self.runtime);
        if best_pending == 0 {
            return Ok(());
        }
        let mut stale_ticks = 0usize;
        let max_ticks = PHASE_TICKS * 4;
        for _ in 0..max_ticks {
            self.step()?;
            let (total, _) = pending_snapshot(&self.runtime);
            if total == 0 {
                return Ok(());
            }
            if total < best_pending {
                best_pending = total;
                stale_ticks = 0;
            } else {
                stale_ticks += 1;
                if stale_ticks >= PHASE_TICKS {
                    let (_, per_node) = pending_snapshot(&self.runtime);
                    bail!(
                        "stalled waiting for external watchtower RPC queues drained (pending={per_node:?})"
                    );
                }
            }
        }
        let (_, per_node) = pending_snapshot(&self.runtime);
        bail!(
            "timed out waiting for external watchtower RPC queues drained (pending={per_node:?})"
        )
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

    fn step(&mut self) -> Result<()> {
        if let Some(mut chaos) = self.chaos.take() {
            let result = chaos.advance(&mut self.runtime, &self.coverage);
            self.chaos = Some(chaos);
            result?;
        }
        let res = self.runtime.step();
        DRIVER_ELAPSED_MS.set(self.runtime.elapsed().as_millis() as u64);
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
