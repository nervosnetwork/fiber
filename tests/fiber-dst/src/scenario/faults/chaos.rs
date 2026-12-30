use std::cell::Cell;
use std::collections::BTreeSet;
use std::time::Duration;

use crate::chain_fault::ChainFault;
use crate::sqlite_vfs::{BatchTarget, DiskFault};
use anyhow::Result;
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::types::{
    AddTlc, ChannelReadyV2, ClosingSignedV2, CommitmentSignedV2, FiberMessage,
    ReestablishChannelV2, RemoveTlc,
};
use fnn::fiber::{ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256};
use fnn::fiber_types::schema::{
    CKB_INVOICE_STATUS_PREFIX, HOLD_TLC_PREFIX, PAYMENT_SESSION_PREFIX, PREIMAGE_PREFIX,
};
use fnn::fiber_types::{HashAlgorithm, RemoveTlcFulfill, RemoveTlcReason};
use rand::seq::{IteratorRandom, SliceRandom};
use rand::Rng;
use serde_json::{json, Value};

use crate::harness::Harness;
use crate::host::{
    AdversarialDelayRule, FrameKindFilter, FrameLoss, FrameMatcher, InjectedWireAction, TcpFault,
    NAMES,
};
use crate::prng::SimPrng;
use crate::scenario::domain_rng;
use crate::scenario::funding::mutable_key;
use crate::tower::{TowerMode, TowerRpcFault};
use fnn::invoice::{CkbInvoiceStatus, InvoiceStore, PreimageStore};
use fnn::store::Store;

use super::{Fault, Injection, MailboxTarget, ProtocolPoint};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Node(usize),
    Link(usize, usize),
    DirectedLink(usize, usize),
}

impl Target {
    fn conflicts_directed(self, from: usize, to: usize) -> bool {
        let unordered = (from.min(to), from.max(to));
        match self {
            Self::Link(a, b) => (a, b) == unordered,
            Self::DirectedLink(a, b) => (a, b) == (from, to),
            Self::Node(_) => false,
        }
    }

    fn touches_unordered_link(self, a: usize, b: usize) -> bool {
        let unordered = (a.min(b), a.max(b));
        match self {
            Self::Link(x, y) => (x, y) == unordered,
            Self::DirectedLink(x, y) => (x.min(y), x.max(y)) == unordered,
            Self::Node(_) => false,
        }
    }
}

struct Active {
    target: Target,
    ends: Duration,
    fault: Injection,
    label: &'static str,
}

struct Cut {
    node: usize,
    channel: Hash256,
    point: ProtocolPoint,
    watched_payment: Option<Hash256>,
    in_payment_wave: bool,
    expires: Duration,
    fault: Injection,
}

const PAYMENT_CUT_MAX_HITS_PER_POINT: usize = 2;
const PAYMENT_BATCH_MAX_HITS_PER_KIND: usize = 2;
const PAYMENT_BATCH_TOTAL_LIMIT: usize = 10;
const PAYMENT_POINTS: [ProtocolPoint; 12] = [
    ProtocolPoint::ForwardFulfill,
    ProtocolPoint::CommitmentAck,
    ProtocolPoint::CommitmentSignedPersisted,
    ProtocolPoint::RemoveConfirmedBeforeRelay,
    ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify,
    ProtocolPoint::AttemptPreimagePersistedBeforeSession,
    ProtocolPoint::InboundCommittedBeforeApplyAdd,
    ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck,
    ProtocolPoint::HoldTlcSettledBeforeRelay,
    ProtocolPoint::PeerFailRecordedBeforeAck,
    ProtocolPoint::ForwardRemoveFail,
    ProtocolPoint::InvoiceMarkedReceived,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(in crate::scenario) enum FaultCategory {
    Crash,
    Partition,
    Storage,
    NetworkFrame,
    Mailbox,
    Chain,
    Watchtower,
    ProtocolPause,
}

impl FaultCategory {
    const fn index(self) -> usize {
        match self {
            Self::Crash => 0,
            Self::Partition => 1,
            Self::Storage => 2,
            Self::NetworkFrame => 3,
            Self::Mailbox => 4,
            Self::Chain => 5,
            Self::Watchtower => 6,
            Self::ProtocolPause => 7,
        }
    }
}

fn active_label_category(label: &str) -> Option<FaultCategory> {
    if matches!(label, "eclipse-partition-link" | "bisection-partition-link") {
        return None;
    }
    if label.starts_with("tower-rpc")
        || label == "tower-partition"
        || label == "watchtower-sqlite"
        || label == "watchtower-chain"
    {
        return Some(FaultCategory::Watchtower);
    }
    if label.starts_with("sqlite")
        || matches!(
            label,
            "startup-reconcile-sqlite" | "wal_torn_write" | "silent_page_bitrot"
        )
    {
        return Some(FaultCategory::Storage);
    }
    match label {
        "crash" | "freeze-node" => Some(FaultCategory::Crash),
        "partition"
        | "asymmetric_partition"
        | "eclipse-partition"
        | "nontransitive-partition"
        | "bisection-partition" => Some(FaultCategory::Partition),
        "mailbox" | "mailbox-actor" => Some(FaultCategory::Mailbox),
        "chain-fault" | "opening-chain-timeout" => Some(FaultCategory::Chain),
        _ => Some(FaultCategory::NetworkFrame),
    }
}

fn payment_point_index(point: ProtocolPoint) -> Option<usize> {
    PAYMENT_POINTS
        .iter()
        .position(|&candidate| candidate as u8 == point as u8)
}

fn is_tier1_payment_cut(point: ProtocolPoint) -> bool {
    matches!(
        point,
        ProtocolPoint::ForwardFulfill
            | ProtocolPoint::AttemptPreimagePersistedBeforeSession
            | ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
            | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck
            | ProtocolPoint::HoldTlcSettledBeforeRelay
            | ProtocolPoint::InvoiceMarkedReceived
            | ProtocolPoint::PeerFailRecordedBeforeAck
            | ProtocolPoint::ForwardRemoveFail
    )
}

fn batch_write_index(kind: BatchWrite) -> usize {
    match kind {
        BatchWrite::Channel => 0,
        BatchWrite::InvoiceStatus => 1,
        BatchWrite::HoldTlc => 2,
        BatchWrite::Preimage => 3,
        BatchWrite::PaymentSession => 4,
        BatchWrite::AttemptIndex => 5,
    }
}

fn batch_label_index(label: &str) -> Option<usize> {
    match label {
        "sqlite-batch" => Some(0),
        "sqlite-batch-invoice-status" => Some(1),
        "sqlite-batch-hold-tlc" => Some(2),
        "sqlite-batch-preimage" => Some(3),
        "sqlite-batch-payment-session" => Some(4),
        "sqlite-batch-attempt-index" => Some(5),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FaultProfile {
    Balanced,
    WatchtowerHostile,
    RelayCrashStorm,
    ChainReorgStress,
}

thread_local! {
    static FAULT_PROFILE_OVERRIDE: Cell<Option<FaultProfile>> = const { Cell::new(None) };
}

/// Run `f` with an optional explicit [`FaultProfile`] override (used by coverage-guided sweeps
/// and CLI `--fault-profile`). Always restores the previous override on exit.
pub fn with_fault_profile_override<R>(profile: Option<FaultProfile>, f: impl FnOnce() -> R) -> R {
    struct Guard(Option<FaultProfile>);
    impl Drop for Guard {
        fn drop(&mut self) {
            FAULT_PROFILE_OVERRIDE.with(|slot| slot.set(self.0));
        }
    }
    let prev = FAULT_PROFILE_OVERRIDE.with(|slot| slot.replace(profile));
    let _guard = Guard(prev);
    f()
}

pub(crate) fn current_fault_profile_override() -> Option<FaultProfile> {
    FAULT_PROFILE_OVERRIDE.with(|slot| slot.get())
}

impl FaultProfile {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Balanced => "balanced",
            Self::WatchtowerHostile => "watchtower-hostile",
            Self::RelayCrashStorm => "relay-crash-storm",
            Self::ChainReorgStress => "chain-reorg-stress",
        }
    }

    pub fn parse(name: &str) -> anyhow::Result<Self> {
        match name {
            "balanced" => Ok(Self::Balanced),
            "watchtower-hostile" => Ok(Self::WatchtowerHostile),
            "relay-crash-storm" => Ok(Self::RelayCrashStorm),
            "chain-reorg-stress" => Ok(Self::ChainReorgStress),
            other => anyhow::bail!(
                "unknown fault profile {other} (expected balanced|watchtower-hostile|relay-crash-storm|chain-reorg-stress)"
            ),
        }
    }

    /// Deterministically bias the next seed's profile toward any under-covered probe families
    /// observed in prior runs' `zero_hit_probes`.
    pub fn choose_coverage_guided(seed: u64, zero_hit_probes: &[String]) -> Self {
        let mut wt_score = 0usize;
        let mut reorg_score = 0usize;
        let mut relay_score = 0usize;
        for probe in zero_hit_probes {
            let p = probe.to_ascii_lowercase();
            if p.contains("watchtower")
                || p.contains("breach")
                || p.contains("rbf")
                || p.contains("revoked")
            {
                wt_score += 1;
            } else if p.contains("reorg") || p.contains("chain") || p.contains("ckb") {
                reorg_score += 1;
            } else if p.contains("relay")
                || p.contains("pause")
                || p.contains("crash")
                || p.contains("restart")
            {
                relay_score += 1;
            }
        }
        let max_score = wt_score.max(reorg_score).max(relay_score);
        if max_score == 0 {
            return Self::from_seed_unoverridden(seed);
        }
        let mut candidates = Vec::with_capacity(3);
        if wt_score == max_score {
            candidates.push(Self::WatchtowerHostile);
        }
        if reorg_score == max_score {
            candidates.push(Self::ChainReorgStress);
        }
        if relay_score == max_score {
            candidates.push(Self::RelayCrashStorm);
        }
        candidates[domain_rng(seed, b"covguide").random_range(0..candidates.len())]
    }

    fn from_seed_unoverridden(seed: u64) -> Self {
        const ALL: [FaultProfile; 4] = [
            FaultProfile::Balanced,
            FaultProfile::WatchtowerHostile,
            FaultProfile::RelayCrashStorm,
            FaultProfile::ChainReorgStress,
        ];
        ALL[domain_rng(seed, b"faultpro").random_range(0..ALL.len())]
    }

    pub fn from_seed(seed: u64) -> Self {
        if let Some(override_profile) = FAULT_PROFILE_OVERRIDE.with(Cell::get) {
            return override_profile;
        }
        Self::from_seed_unoverridden(seed)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::scenario) enum BatchWrite {
    Channel,
    InvoiceStatus,
    HoldTlc,
    Preimage,
    PaymentSession,
    AttemptIndex,
}

pub(in crate::scenario) fn metadata_batch_write(seed: u64) -> BatchWrite {
    const METADATA: [BatchWrite; 5] = [
        BatchWrite::InvoiceStatus,
        BatchWrite::HoldTlc,
        BatchWrite::Preimage,
        BatchWrite::PaymentSession,
        BatchWrite::AttemptIndex,
    ];
    METADATA[domain_rng(seed, b"metawave").random_range(0..METADATA.len())]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::scenario) enum PostExpiryBurstKind {
    OnchainSweep,
    HoldExpire,
}

struct PaymentWave {
    wave_start: Duration,
    points: Vec<ProtocolPoint>,
    cut_limit: usize,
    cut_hits: usize,
    point_hits: [usize; PAYMENT_POINTS.len()],
    batch_kinds: Vec<(BatchWrite, DiskFault)>,
    batch_hits: [usize; 6],
    batch_cooldown_until: [Duration; 6],
    close_points: Vec<ProtocolPoint>,
    hold_expire_bursts: usize,
    onchain_sweep_bursts: usize,
    post_expiry_only_until: Option<Duration>,
    tcp_chunking_fired: bool,
    read_io_fired: bool,
    nontransitive_fired: bool,
    corrupt_wire_count: usize,
    silent_bitrot_probes: usize,
    large_wave: bool,
    snapshot_ticks: u64,
}

impl PaymentWave {
    fn point_hit_count(&self, point: ProtocolPoint) -> usize {
        payment_point_index(point).map_or(usize::MAX, |idx| self.point_hits[idx])
    }

    fn can_arm(&self, cuts: &[Cut], point: ProtocolPoint) -> bool {
        self.cut_hits + cuts.iter().filter(|cut| cut.in_payment_wave).count() < self.cut_limit
            && self.point_hit_count(point) < PAYMENT_CUT_MAX_HITS_PER_POINT
            && !cuts.iter().any(|cut| cut.point as u8 == point as u8)
    }

    fn total_batch_hits(&self) -> usize {
        self.batch_hits.iter().sum()
    }
}

pub(in crate::scenario) struct Chaos {
    rng: SimPrng,
    next: Duration,
    stop: Option<Duration>,
    opening_deadline: Option<Duration>,
    active: Vec<Active>,
    external_reservations: Vec<(usize, FaultCategory)>,
    protected_open: Option<(usize, usize)>,
    protected_node: Option<usize>,
    cuts: Vec<Cut>,
    relays: BTreeSet<usize>,
    fired_categories: BTreeSet<FaultCategory>,
    launched: usize,
    funding_cuts: usize,
    funding_abort_cuts: usize,
    gentle_funding: bool,
    payment_wave: Option<PaymentWave>,
    long_delay_rng: Option<SimPrng>,
    adversarial_rng: Option<SimPrng>,
    eclipse_rng: Option<SimPrng>,
    storage_chaos_rng: Option<SimPrng>,
    profile: FaultProfile,
    groce_weights: [u64; 8],
}

impl Chaos {
    pub(in crate::scenario) fn new(seed: u64) -> Self {
        let mut rng = SimPrng::from_seed(seed).fork("chaos_main");
        Self {
            next: Duration::from_millis(rng.random_range(5..=30)),
            rng,
            stop: None,
            opening_deadline: None,
            active: Vec::new(),
            external_reservations: Vec::new(),
            protected_open: None,
            protected_node: None,
            cuts: Vec::new(),
            relays: BTreeSet::new(),
            fired_categories: BTreeSet::new(),
            launched: 0,
            funding_cuts: 0,
            funding_abort_cuts: 0,
            gentle_funding: false,
            payment_wave: None,
            long_delay_rng: super::long_delay_rng(seed),
            adversarial_rng: None,
            eclipse_rng: None,
            storage_chaos_rng: None,
            profile: FaultProfile::from_seed(seed),
            groce_weights: [4u64; 8],
        }
    }

    /// Apply Groce-style swarm fault-category weights: any category with weight `0` is disabled
    /// for this seed to unmask deeper interactions among the remaining categories.
    pub(in crate::scenario) fn with_groce_weights(mut self, weights: [u64; 8]) -> Self {
        self.groce_weights = weights;
        self
    }

    fn category_enabled(&self, cat: FaultCategory) -> bool {
        self.groce_weights[cat.index()] > 0
    }

    pub(in crate::scenario) fn with_adversarial(mut self, seed: u64) -> Self {
        self.adversarial_rng = Some(SimPrng::from_seed(seed).fork("chaos_adversarial"));
        self.eclipse_rng = Some(domain_rng(seed, b"eclipsen"));
        self
    }

    pub(in crate::scenario) fn with_storage_chaos(mut self, seed: u64) -> Self {
        self.storage_chaos_rng = Some(SimPrng::from_seed(seed).fork("chaos_storage"));
        self
    }

    pub(in crate::scenario) fn with_swarm_funding(mut self, seed: u64) -> Self {
        self.gentle_funding = !domain_rng(seed, b"fundprof").random_ratio(1, 4);
        if self.gentle_funding {
            self.next = Duration::from_millis(self.rng.random_range(140..=280));
        }
        self
    }

    pub(in crate::scenario) fn begin_payment_wave(
        &mut self,
        seed: u64,
        now: Duration,
        stop: Duration,
        planned_orders: usize,
    ) {
        const BATCH_FAULTS: [DiskFault; 5] = [
            DiskFault::WriteIo,
            DiskFault::TornWrite,
            DiskFault::DiskFull,
            DiskFault::SyncIo,
            DiskFault::Locked,
        ];
        let mut paym_rng = domain_rng(seed, b"paym-cut");
        let mut points = if self.profile == FaultProfile::RelayCrashStorm {
            let mut priority = vec![
                ProtocolPoint::ForwardFulfill,
                ProtocolPoint::ForwardRemoveFail,
                ProtocolPoint::InboundCommittedBeforeApplyAdd,
            ];
            let mut rest: Vec<_> = PAYMENT_POINTS
                .iter()
                .copied()
                .filter(|p| {
                    !matches!(
                        p,
                        ProtocolPoint::ForwardFulfill
                            | ProtocolPoint::ForwardRemoveFail
                            | ProtocolPoint::InboundCommittedBeforeApplyAdd
                    )
                })
                .collect();
            priority.shuffle(&mut paym_rng);
            rest.shuffle(&mut paym_rng);
            priority.extend(rest);
            priority
        } else {
            let mut pts = PAYMENT_POINTS.to_vec();
            pts.shuffle(&mut paym_rng);
            pts
        };
        let _ = &mut points;
        let mut metadata_rng = domain_rng(seed, b"metafalt");
        let primary_meta = metadata_batch_write(seed);
        let mut rest_batches = vec![
            BatchWrite::HoldTlc,
            BatchWrite::PaymentSession,
            BatchWrite::InvoiceStatus,
            BatchWrite::Preimage,
            BatchWrite::Channel,
            BatchWrite::AttemptIndex,
        ];
        rest_batches.retain(|&kind| kind != primary_meta);
        rest_batches.shuffle(&mut metadata_rng);
        let mut batch_kinds = Vec::with_capacity(6);
        batch_kinds.push((
            primary_meta,
            BATCH_FAULTS[metadata_rng.random_range(0..BATCH_FAULTS.len())],
        ));
        for kind in rest_batches {
            batch_kinds.push((
                kind,
                BATCH_FAULTS[metadata_rng.random_range(0..BATCH_FAULTS.len())],
            ));
        }

        let mut close_rng = domain_rng(seed, b"closecut");
        let coop_close = if close_rng.random_ratio(1, 2) {
            ProtocolPoint::ClosingSignedPersisted
        } else if close_rng.random() {
            ProtocolPoint::ShutdownPersistedBeforeSend
        } else {
            ProtocolPoint::CoopCloseBroadcastBeforePersist
        };
        let uncoop_close = match self.profile {
            FaultProfile::WatchtowerHostile => ProtocolPoint::WatchtowerTxSent,
            FaultProfile::ChainReorgStress => ProtocolPoint::ForceCloseBroadcastBeforePersist,
            _ if close_rng.random() => ProtocolPoint::WatchtowerTxSent,
            _ => ProtocolPoint::ForceCloseBroadcastBeforePersist,
        };
        let close_points = vec![coop_close, uncoop_close];
        let cut_limit = (planned_orders / 4).clamp(12, 24);

        self.fired_categories.clear();
        self.payment_wave = Some(PaymentWave {
            wave_start: now,
            points,
            cut_limit,
            cut_hits: 0,
            point_hits: [0; PAYMENT_POINTS.len()],
            batch_kinds,
            batch_hits: [0; 6],
            batch_cooldown_until: [Duration::ZERO; 6],
            close_points,
            hold_expire_bursts: 0,
            onchain_sweep_bursts: 0,
            post_expiry_only_until: None,
            tcp_chunking_fired: false,
            read_io_fired: false,
            nontransitive_fired: false,
            corrupt_wire_count: 0,
            silent_bitrot_probes: 0,
            large_wave: planned_orders > 256,
            snapshot_ticks: 0,
        });
        self.next = now + Duration::from_millis(self.rng.random_range(15..=35));
        self.stop_at(stop);
    }

    pub(in crate::scenario) fn protect_open(&mut self, a: usize, b: usize) {
        self.protected_open = Some((a.min(b), a.max(b)));
        self.opening_deadline = None;
    }

    pub(in crate::scenario) fn unprotect_open(&mut self) {
        self.protected_open = None;
    }

    pub(in crate::scenario) fn open_ready(&self, a: usize, b: usize) -> bool {
        self.active
            .iter()
            .all(|active| !blocks_open(active.target, a, b))
            && self.cuts.iter().all(|cut| cut.node != a && cut.node != b)
    }

    pub(in crate::scenario) fn after_accept(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        a: usize,
        b: usize,
        channel: Hash256,
    ) -> Result<()> {
        let now = harness.elapsed();
        self.protected_open = None;
        self.opening_deadline = Some(now + Duration::from_millis(250));
        let mut armed_abort_cut = false;
        if !self.gentle_funding
            && self.cuts.is_empty()
            && (self.funding_cuts == 0 || self.rng.random_ratio(1, 4))
        {
            let node = if self.rng.random() { a } else { b };
            let preceding_hits = if self.funding_cuts == 0 {
                0
            } else {
                self.rng.random_range(0..2)
            };
            let temp_channel = find_negotiating_temp_channel(harness, a, b, channel);
            let can_abort_cut = self.funding_abort_cuts == 0
                && self.funding_cuts > 0
                && self.node_can_fault(harness, a)
                && self.node_can_fault(harness, b)
                && !self
                    .active
                    .iter()
                    .any(|w| w.label == "opening-chain-timeout");
            let ext_choice = (self.funding_cuts > 0)
                .then(|| self.eclipse_rng.as_mut().map(|rng| rng.random_range(0..6)))
                .flatten();
            if ext_choice == Some(0) && can_abort_cut {
                // Pair a short opener CKB timeout with the acceptor abort pause so
                // `FundingAbortDeletedBeforeWatchtowerNotify` is genuinely reachable.
                let timeout_injection = Fault::Chain {
                    node: a,
                    request: None,
                    fault: ChainFault::Timeout(Duration::from_millis(20)),
                }
                .inject(harness)?;
                self.active.push(Active {
                    target: Target::Node(a),
                    ends: now + Duration::from_millis(400),
                    fault: timeout_injection,
                    label: "opening-chain-timeout",
                });
                self.arm_cut(
                    harness,
                    coverage,
                    b,
                    channel,
                    channel,
                    ProtocolPoint::FundingAbortDeletedBeforeWatchtowerNotify,
                    0,
                    now + Duration::from_secs(10),
                    false,
                )?;
                self.funding_abort_cuts += 1;
                self.funding_cuts += 1;
                armed_abort_cut = true;
            } else if matches!(ext_choice, Some(1 | 2)) && temp_channel.is_some() {
                let temp_id = temp_channel.expect("checked Some");
                self.arm_cut(
                    harness,
                    coverage,
                    a,
                    channel,
                    temp_id,
                    ProtocolPoint::ChannelIdRewritten,
                    0,
                    now + Duration::from_secs(10),
                    false,
                )?;
                self.funding_cuts += 1;
            } else {
                self.arm_cut(
                    harness,
                    coverage,
                    node,
                    channel,
                    channel,
                    ProtocolPoint::FundingPersisted,
                    preceding_hits,
                    now + Duration::from_secs(10),
                    false,
                )?;
                self.funding_cuts += 1;
            }
        }
        // Optional opening-phase `AnnouncementSignatures` drop + reconnect fault on public
        // channels to stress one-sided opening recovery (#1797) under `AnnouncementReplayOracle`.
        let link = (a.min(b), a.max(b));
        if !armed_abort_cut
            && !self.gentle_funding
            && channel_is_public(harness, a, b, channel)
            && harness.link(link.0, link.1)
            && !self
                .active
                .iter()
                .any(|w| w.target.touches_unordered_link(link.0, link.1))
        {
            if let Some(rng) = self.eclipse_rng.as_mut() {
                if rng.random_ratio(1, 3) {
                    let (from, to) = if rng.random() { (a, b) } else { (b, a) };
                    let length = rng.random_range(250..=450);
                    harness.note(format_args!(
                        "chaos opening-drop-announcement {}->{} channel={channel} duration={length}ms",
                        NAMES[from], NAMES[to]
                    ));
                    coverage.arm("chaos:opening-drop-announcement");
                    let injection = Fault::BlackholePeer {
                        from,
                        to,
                        matcher: FrameMatcher::channel(
                            FrameKindFilter::AnnouncementSignatures,
                            channel,
                        ),
                    }
                    .inject(harness)?;
                    self.active.push(Active {
                        target: Target::Link(link.0, link.1),
                        ends: now + Duration::from_millis(length),
                        fault: injection,
                        label: "opening-drop-announcement",
                    });
                }
            }
        }
        Ok(())
    }

    fn evict_cut(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        evict_idx: usize,
    ) {
        let evicted = self.cuts.remove(evict_idx);
        let hit = evicted.fault.hit(harness);
        if !hit {
            coverage.disarm(format!("pause:{:?}", evicted.point));
        }
        evicted.fault.heal(harness);
    }

    fn resolve_watchtower_node(harness: &Harness, node: usize) -> usize {
        harness
            .watchtowers
            .as_ref()
            .and_then(|towers| towers.get(node))
            .map_or(node, |tower| tower.server_index())
    }

    fn has_external_watchtower_reservation(&self, harness: &Harness, node: usize) -> bool {
        let server_idx = Self::resolve_watchtower_node(harness, node);
        self.external_reservations.iter().any(|&(n, cat)| {
            (n == server_idx || n == node)
                && matches!(cat, FaultCategory::Watchtower | FaultCategory::Crash)
        })
    }

    #[allow(dead_code)]
    pub(in crate::scenario) fn has_active_node_or_watchtower_fault(
        &self,
        harness: &Harness,
        node: usize,
    ) -> bool {
        let server_idx = Self::resolve_watchtower_node(harness, node);
        self.active.iter().any(|a| {
            let cat = active_label_category(a.label);
            (a.target == Target::Node(node)
                && matches!(
                    cat,
                    Some(FaultCategory::Storage | FaultCategory::Watchtower | FaultCategory::Crash)
                ))
                || (a.target == Target::Node(server_idx) && cat == Some(FaultCategory::Watchtower))
        }) || self.external_reservations.iter().any(|&(n, cat)| {
            (n == node
                && matches!(
                    cat,
                    FaultCategory::Storage | FaultCategory::Watchtower | FaultCategory::Crash
                ))
                || (n == server_idx && cat == FaultCategory::Watchtower)
        })
    }

    pub(in crate::scenario) fn has_active_node_fault_in(
        &self,
        node: usize,
        categories: &[FaultCategory],
    ) -> bool {
        self.active.iter().any(|a| {
            a.target == Target::Node(node)
                && active_label_category(a.label).is_some_and(|cat| categories.contains(&cat))
        }) || self
            .external_reservations
            .iter()
            .any(|&(n, cat)| n == node && categories.contains(&cat))
    }

    pub(in crate::scenario) fn try_reserve_external(
        &mut self,
        harness: &Harness,
        node: usize,
        category: FaultCategory,
    ) -> Option<usize> {
        let target_node = if category == FaultCategory::Watchtower {
            Self::resolve_watchtower_node(harness, node)
        } else {
            node
        };
        if self.has_active_node_fault_in(target_node, &[FaultCategory::Crash, category]) {
            return None;
        }
        if category == FaultCategory::Watchtower
            && self.active.iter().any(|a| {
                a.target == Target::Node(node)
                    && (a.label.starts_with("tower-rpc") || a.label == "tower-partition")
            })
        {
            return None;
        }
        self.external_reservations.push((target_node, category));
        Some(target_node)
    }

    pub(in crate::scenario) fn release_external(&mut self, node: usize, category: FaultCategory) {
        if let Some(pos) = self
            .external_reservations
            .iter()
            .position(|&(n, c)| n == node && c == category)
        {
            self.external_reservations.swap_remove(pos);
        }
    }

    pub(in crate::scenario) fn release_cuts(&mut self, harness: &mut Harness) {
        for cut in self.cuts.drain(..) {
            cut.fault.heal(harness);
        }
    }

    pub(in crate::scenario) fn finish_open(&mut self, harness: &Harness) {
        self.opening_deadline = None;
        let mut idx = 0;
        while idx < self.cuts.len() {
            if matches!(
                self.cuts[idx].point,
                ProtocolPoint::FundingPersisted
                    | ProtocolPoint::ChannelIdRewritten
                    | ProtocolPoint::FundingAbortDeletedBeforeWatchtowerNotify
            ) {
                let cut = self.cuts.remove(idx);
                // Note: `coverage.arm("pause:...")` was already recorded at arm time,
                // so a missed boundary remains visible to `--assert-coverage` rather than hidden.
                harness.note(format_args!(
                    "chaos missed opening boundary {:?} node={} channel={}",
                    cut.point, NAMES[cut.node], cut.channel
                ));
            } else {
                idx += 1;
            }
        }
    }

    fn arm_payment_cut(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
        snapshot: &LiveMeshSnapshot,
    ) -> Result<()> {
        let Some(wave) = &self.payment_wave else {
            return Ok(());
        };
        if self.cuts.len() >= 3 || wave.cut_hits >= wave.cut_limit {
            return Ok(());
        }
        let mut eligible: Vec<usize> = (0..harness.peers.len())
            .filter(|&node| self.node_can_fault_for(harness, node, FaultCategory::ProtocolPause))
            .collect();
        eligible.shuffle(&mut self.rng);
        // Prefer 0-hit points across BOTH Tier-1 and Tier-2 before arming 1-hit repeats, so rare
        // Tier-2 commitment/ack cuts are never starved behind 1-hit Tier-1 repeats.
        let target = [0usize, 1usize].into_iter().find_map(|exact_hits| {
            [true, false].into_iter().find_map(|tier1| {
                snapshot.find_live_channel(eligible.iter().copied(), |store, state| {
                    wave.points
                        .iter()
                        .copied()
                        .filter(|&point| {
                            is_tier1_payment_cut(point) == tier1
                                && wave.point_hit_count(point) == exact_hits
                                && wave.can_arm(&self.cuts, point)
                        })
                        .find_map(|point| {
                            payment_cut_target(store, state, point)
                                .map(|key| (state.id, key, point))
                        })
                })
            })
        });
        if let Some((node, (channel, key, point))) = target {
            self.arm_cut(
                harness,
                coverage,
                node,
                channel,
                key,
                point,
                0,
                now + Duration::from_secs(2),
                true,
            )?;
        }
        Ok(())
    }

    /// Pre-arm `InvoiceMarkedReceived` on the payee right before submitting a non-hold payment
    /// when `InvoiceMarkedReceived` still has 0 hits, avoiding the same-tick race where
    /// `SettleTlcSet` transitions the invoice out of `Open` before `arm_payment_cut` runs.
    pub(in crate::scenario) fn before_immediate_send(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        payee: usize,
        payment_hash: Hash256,
    ) -> Result<()> {
        let now = harness.elapsed();
        if self.stop.is_some_and(|stop| now >= stop)
            || self
                .payment_wave
                .as_ref()
                .is_none_or(|wave| now < wave.wave_start)
            || self
                .payment_wave
                .as_ref()
                .is_some_and(|wave| wave.post_expiry_only_until.is_some_and(|u| now < u))
        {
            return Ok(());
        }
        let point = ProtocolPoint::InvoiceMarkedReceived;
        let need_arm = self.payment_wave.as_ref().is_some_and(|wave| {
            wave.point_hit_count(point) == 0 && wave.can_arm(&self.cuts, point)
        });
        if !need_arm
            || !self.node_can_fault_for(harness, payee, FaultCategory::ProtocolPause)
            || self
                .cuts
                .iter()
                .any(|c| matches!(c.point, ProtocolPoint::InvoiceMarkedReceived))
        {
            return Ok(());
        }
        if self.cuts.len() >= 3 {
            if let Some(evict_idx) = self
                .cuts
                .iter()
                .position(|cut| !is_tier1_payment_cut(cut.point))
            {
                self.evict_cut(harness, coverage, evict_idx);
            } else {
                return Ok(());
            }
        }
        self.arm_cut(
            harness,
            coverage,
            payee,
            payment_hash,
            payment_hash,
            point,
            0,
            now + Duration::from_millis(1_500),
            true,
        )
    }

    /// Arm targeted protocol pauses and watchtower RPC drops just before dispatching a manual
    /// hold settle or cancel action.
    pub(in crate::scenario) fn before_hold_removal(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        node: usize,
        payment_hash: Hash256,
        action: crate::scenario::swarm::HoldAction,
    ) -> Result<()> {
        let now = harness.elapsed();
        if self.stop.is_some_and(|stop| now >= stop)
            || self
                .payment_wave
                .as_ref()
                .is_some_and(|wave| now < wave.wave_start)
        {
            return Ok(());
        }
        let Ok(store) = harness.store(node) else {
            return Ok(());
        };
        let mut holds = store.get_payment_hold_tlcs(payment_hash);
        holds.sort_unstable_by_key(|hold| (hold.channel_id, hold.tlc_id));
        let Some((channel, remote_pubkey)) = holds.iter().find_map(|hold| {
            let state = harness.channel(node, &hold.channel_id)?;
            (state.connectivity_state == ChannelConnectivityState::Online
                && state
                    .get_received_tlc(fnn::fiber_types::TLCId::Received(hold.tlc_id))
                    .is_some_and(|tlc| tlc.removed_reason.is_none()))
            .then_some((hold.channel_id, state.get_remote_pubkey()))
        }) else {
            return Ok(());
        };

        // Unstarve Preimage / HoldTlc / InvoiceStatus SQLite batch faults right before manual hold
        // settle/cancel inserts the preimage, removes the hold row, and transitions invoice status.
        if matches!(
            action,
            crate::scenario::swarm::HoldAction::Settle | crate::scenario::swarm::HoldAction::Cancel
        ) && self.node_can_fault_for(harness, node, FaultCategory::Storage)
        {
            let active_batches = self
                .active
                .iter()
                .filter(|a| batch_label_index(a.label).is_some())
                .count();
            if active_batches < 2 {
                if let Some(wave) = self.payment_wave.as_ref() {
                    if wave.total_batch_hits() < PAYMENT_BATCH_TOTAL_LIMIT {
                        let hold_candidates: &[BatchWrite] = match action {
                            crate::scenario::swarm::HoldAction::Settle => &[
                                BatchWrite::Preimage,
                                BatchWrite::HoldTlc,
                                BatchWrite::InvoiceStatus,
                            ],
                            _ => &[BatchWrite::HoldTlc, BatchWrite::InvoiceStatus],
                        };
                        let chosen = hold_candidates
                            .iter()
                            .copied()
                            .filter_map(|kind| {
                                let idx = batch_write_index(kind);
                                let fault = wave
                                    .batch_kinds
                                    .iter()
                                    .find_map(|(k, f)| (*k == kind).then_some(*f))?;
                                let already_active = self
                                    .active
                                    .iter()
                                    .any(|a| batch_label_index(a.label) == Some(idx));
                                (!already_active
                                    && wave.batch_hits[idx] < PAYMENT_BATCH_MAX_HITS_PER_KIND
                                    && now >= wave.batch_cooldown_until[idx])
                                    .then_some((kind, fault, wave.batch_hits[idx]))
                            })
                            .min_by_key(|(_, _, hits)| *hits);
                        if let Some((kind, fault, _)) = chosen {
                            let (label, batch) = match kind {
                                BatchWrite::Preimage => (
                                    "sqlite-batch-preimage",
                                    BatchTarget {
                                        put_prefix: Some(vec![PREIMAGE_PREFIX]),
                                        delete_prefix: None,
                                    },
                                ),
                                BatchWrite::HoldTlc => (
                                    "sqlite-batch-hold-tlc",
                                    BatchTarget {
                                        put_prefix: None,
                                        delete_prefix: Some(vec![HOLD_TLC_PREFIX]),
                                    },
                                ),
                                BatchWrite::InvoiceStatus => (
                                    "sqlite-batch-invoice-status",
                                    BatchTarget {
                                        put_prefix: Some(vec![CKB_INVOICE_STATUS_PREFIX]),
                                        delete_prefix: None,
                                    },
                                ),
                                _ => unreachable!(),
                            };
                            harness.note(format_args!(
                                "chaos arm-hold {label} {} {fault:?}",
                                NAMES[node]
                            ));
                            let injection = Fault::Sqlite {
                                node,
                                fault,
                                batch: Some(batch),
                            }
                            .inject(harness)?;
                            coverage.arm(format!("chaos:{label}"));
                            self.active.push(Active {
                                target: Target::Node(node),
                                ends: now + Duration::from_millis(320),
                                fault: injection,
                                label,
                            });
                        }
                    }
                }
            }
        }

        match action {
            crate::scenario::swarm::HoldAction::Settle => {
                // Targeted R10-B3 fault: drop the external watchtower `create_preimage` RPC on
                // settlement so a concurrent/subsequent crash exercises startup preimage
                // republication (`republish_live_tlc_preimages`).
                let has_external_tower = harness
                    .watchtowers
                    .as_ref()
                    .and_then(|towers| {
                        let t = towers.get(node)?;
                        let srv = towers.get(t.server_index())?;
                        Some(
                            t.mode == TowerMode::External
                                && *t.enabled.borrow()
                                && *srv.enabled.borrow()
                                && srv.actor.borrow().is_some(),
                        )
                    })
                    .unwrap_or(false);
                let has_rpc_on = self
                    .active
                    .iter()
                    .any(|a| a.target == Target::Node(node) && a.label.starts_with("tower-rpc"));
                if has_external_tower
                    && !has_rpc_on
                    && !self.has_external_watchtower_reservation(harness, node)
                    && harness.node_available(node)
                    && self.protected_node != Some(node)
                {
                    let should_drop = self
                        .storage_chaos_rng
                        .as_mut()
                        .is_some_and(|rng| rng.random_ratio(7, 20));
                    if should_drop {
                        let tower_fault = TowerRpcFault::DropRequest {
                            method: Some("create_preimage"),
                            once: true,
                        };
                        harness.note(format_args!(
                            "chaos tower-create-preimage-drop-on-settle {} hash={payment_hash}",
                            NAMES[node]
                        ));
                        coverage.arm("chaos:tower-create-preimage-drop-on-settle");
                        let injection = Fault::TowerRpc {
                            node,
                            fault: tower_fault,
                        }
                        .inject(harness)?;
                        self.active.push(Active {
                            target: Target::Node(node),
                            ends: now + Duration::from_millis(350),
                            fault: injection,
                            label: "tower-rpc-create-preimage-drop",
                        });
                    }
                }

                let point = ProtocolPoint::HoldTlcSettledBeforeRelay;
                if self
                    .payment_wave
                    .as_ref()
                    .is_none_or(|wave| !wave.can_arm(&self.cuts, point))
                    || !self.node_can_fault_for(harness, node, FaultCategory::ProtocolPause)
                {
                    return Ok(());
                }
                if self.cuts.len() >= 3 {
                    let need_first_hit = self
                        .payment_wave
                        .as_ref()
                        .is_some_and(|wave| wave.point_hit_count(point) == 0);
                    if need_first_hit {
                        if let Some(evict_idx) = self
                            .cuts
                            .iter()
                            .position(|cut| !is_tier1_payment_cut(cut.point))
                        {
                            self.evict_cut(harness, coverage, evict_idx);
                        } else {
                            return Ok(());
                        }
                    } else {
                        return Ok(());
                    }
                }
                self.arm_cut(
                    harness,
                    coverage,
                    node,
                    channel,
                    payment_hash,
                    point,
                    0,
                    now + Duration::from_millis(1_500),
                    true,
                )?;
            }
            crate::scenario::swarm::HoldAction::Cancel => {
                // Targeted R10-D3 fault: pre-arm upstream fail-path pause points right before
                // `CancelInvoice` sends `RemoveTlc(Fail)` + `CommitmentSigned` to the upstream
                // peer.
                let Some(peer_idx) = harness.peers.iter().position(|pk| *pk == remote_pubkey)
                else {
                    return Ok(());
                };
                if !self.node_can_fault_for(harness, peer_idx, FaultCategory::ProtocolPause) {
                    return Ok(());
                }
                let Some(wave) = self.payment_wave.as_ref() else {
                    return Ok(());
                };
                let mut candidates = Vec::with_capacity(2);
                let peer_has_forwarded_tlc =
                    harness.channel(peer_idx, &channel).is_some_and(|st| {
                        st.tlc_state
                            .offered_tlcs
                            .tlcs
                            .iter()
                            .any(|tlc| tlc.forwarding_tlc.is_some() && tlc.removed_reason.is_none())
                    });
                if peer_has_forwarded_tlc {
                    // Prioritize `ForwardRemoveFail` ahead of `PeerFailRecordedBeforeAck` when a
                    // relayed TLC is present so 0-hit tie-breaking exercises the relay fail path.
                    candidates.push(ProtocolPoint::ForwardRemoveFail);
                }
                candidates.push(ProtocolPoint::PeerFailRecordedBeforeAck);
                let Some(point) = candidates
                    .into_iter()
                    .filter(|&p| wave.can_arm(&self.cuts, p))
                    .min_by_key(|&p| wave.point_hit_count(p))
                else {
                    return Ok(());
                };
                if self.cuts.len() >= 3 {
                    let need_first_hit = wave.point_hit_count(point) == 0;
                    if need_first_hit {
                        if let Some(evict_idx) = self
                            .cuts
                            .iter()
                            .position(|cut| !is_tier1_payment_cut(cut.point))
                        {
                            self.evict_cut(harness, coverage, evict_idx);
                        } else {
                            return Ok(());
                        }
                    } else {
                        return Ok(());
                    }
                }
                self.arm_cut(
                    harness,
                    coverage,
                    peer_idx,
                    channel,
                    channel,
                    point,
                    0,
                    now + Duration::from_millis(1_500),
                    true,
                )?;
            }
            crate::scenario::swarm::HoldAction::Expire => {}
        }
        Ok(())
    }

    /// Return the closing boundaries selected for the current payment wave.
    pub(in crate::scenario) fn closing_cuts(&self) -> Vec<ProtocolPoint> {
        self.payment_wave
            .as_ref()
            .map(|wave| wave.close_points.clone())
            .unwrap_or_default()
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::scenario) fn arm_extra_cut(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        node: usize,
        channel: Hash256,
        point: ProtocolPoint,
        preceding_hits: usize,
        expires: Duration,
    ) -> Result<()> {
        if self
            .cuts
            .iter()
            .any(|c| c.node == node && c.channel == channel && c.point as u8 == point as u8)
        {
            return Ok(());
        }
        self.arm_cut(
            harness,
            coverage,
            node,
            channel,
            channel,
            point,
            preceding_hits,
            expires,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn arm_cut(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        node: usize,
        channel: Hash256,
        key: Hash256,
        point: ProtocolPoint,
        preceding_hits: usize,
        expires: Duration,
        in_payment_wave: bool,
    ) -> Result<()> {
        harness.note(format_args!(
            "chaos arm {point:?} node={} channel={channel} occurrence={}",
            NAMES[node],
            preceding_hits + 1
        ));
        let watched_payment = match point {
            ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
            | ProtocolPoint::AttemptPreimagePersistedBeforeSession
            | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck => {
                harness.channel(node, &channel).and_then(|state| {
                    state
                        .tlc_state
                        .offered_tlcs
                        .tlcs
                        .iter()
                        .find(|tlc| {
                            tlc.attempt_id.is_some()
                                && tlc.forwarding_tlc.is_none()
                                && tlc.removed_reason.is_none()
                        })
                        .map(|tlc| tlc.payment_hash)
                })
            }
            ProtocolPoint::ForwardFulfill => harness.channel(node, &channel).and_then(|state| {
                state
                    .tlc_state
                    .offered_tlcs
                    .tlcs
                    .iter()
                    .chain(state.session.remove_effects.iter().map(|(tlc, _)| tlc))
                    .find(|tlc| {
                        tlc.forwarding_tlc.is_some()
                            && !matches!(
                                tlc.removed_reason,
                                Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_))
                            )
                    })
                    .map(|tlc| tlc.payment_hash)
            }),
            ProtocolPoint::InvoiceMarkedReceived | ProtocolPoint::HoldTlcSettledBeforeRelay => {
                Some(key)
            }
            _ => None,
        };
        coverage.arm(format!("pause:{point:?}"));
        self.cuts.push(Cut {
            node,
            channel,
            point,
            watched_payment,
            in_payment_wave,
            expires,
            fault: Fault::ProtocolPause {
                node,
                channel: key,
                point,
                preceding_hits,
            }
            .inject(harness)?,
        });
        Ok(())
    }

    fn arm_payment_batches(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
        snapshot: &LiveMeshSnapshot,
    ) -> Result<()> {
        let Some(wave) = &self.payment_wave else {
            return Ok(());
        };
        if wave.total_batch_hits() >= PAYMENT_BATCH_TOTAL_LIMIT {
            return Ok(());
        }
        let mut active_batches = self
            .active
            .iter()
            .filter(|a| batch_label_index(a.label).is_some())
            .count();
        if active_batches >= 2 {
            return Ok(());
        }
        let candidates: Vec<(BatchWrite, DiskFault)> = [0usize, 1usize]
            .into_iter()
            .flat_map(|exact_hits| {
                wave.batch_kinds.iter().copied().filter(move |(kind, _)| {
                    let idx = batch_write_index(*kind);
                    wave.batch_hits[idx] == exact_hits
                        && wave.batch_hits[idx] < PAYMENT_BATCH_MAX_HITS_PER_KIND
                        && now >= wave.batch_cooldown_until[idx]
                })
            })
            .collect();
        for (kind, fault) in candidates {
            if active_batches >= 2 {
                break;
            }
            let idx = batch_write_index(kind);
            if self
                .active
                .iter()
                .any(|a| batch_label_index(a.label) == Some(idx))
            {
                continue;
            }
            let mut eligible: Vec<usize> = (0..harness.peers.len())
                .filter(|&node| self.node_can_fault_for(harness, node, FaultCategory::Storage))
                .collect();
            eligible.shuffle(&mut self.rng);
            let Some((node, (label, batch))) = snapshot
                .find_live_channel(eligible.into_iter(), |store, state| {
                    batch_target(kind, store, state)
                })
            else {
                continue;
            };
            harness.note(format_args!("chaos arm {label} {} {fault:?}", NAMES[node]));
            let injection = Fault::Sqlite {
                node,
                fault,
                batch: Some(batch),
            }
            .inject(harness)?;
            coverage.arm(format!("chaos:{label}"));
            self.active.push(Active {
                target: Target::Node(node),
                ends: now + Duration::from_millis(260),
                fault: injection,
                label,
            });
            active_batches += 1;
        }
        Ok(())
    }

    pub(in crate::scenario) fn stop_at(&mut self, time: Duration) {
        self.stop = Some(time);
    }

    /// Arm a bounded fault burst (`120..=220ms`, max 2 per wave) right around a post-wave
    /// virtual-clock fast-forward (`advance_clock_past`) so real watchtower sweeps and hold/MPP
    /// expiries execute under active chain/watchtower/crash/pause faults instead of a 100%
    /// fault-free drain window.
    pub(in crate::scenario) fn arm_post_expiry_burst(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        kind: PostExpiryBurstKind,
        focus_nodes: &[usize],
        focus_channel: Option<Hash256>,
    ) -> Result<()> {
        let Some(wave) = self.payment_wave.as_mut() else {
            return Ok(());
        };
        let burst_count = match kind {
            PostExpiryBurstKind::HoldExpire => wave.hold_expire_bursts,
            PostExpiryBurstKind::OnchainSweep => wave.onchain_sweep_bursts,
        };
        if burst_count >= 2 {
            return Ok(());
        }
        let now = harness.elapsed();
        let dur_ms = self.rng.random_range(120..=220u64);
        let dur = Duration::from_millis(dur_ms);
        let mut armed_any = false;

        match kind {
            PostExpiryBurstKind::OnchainSweep => {
                // 1) Watchtower chain or watchtower SQLite fault on a live watchtower serving
                //    the closing endpoints.
                let mut watchtower_chain_offline = false;
                let mut watchtower_sqlite_armed = false;
                if let Some(towers) = &harness.watchtowers {
                    let shared = harness.watchtower_disks.len() == 1
                        && towers.len() > 1
                        && towers[0].mode == TowerMode::External;
                    let mut tower_candidates: Vec<usize> = if shared {
                        vec![0]
                    } else if !focus_nodes.is_empty() {
                        focus_nodes.to_vec()
                    } else {
                        (0..towers.len()).collect()
                    };
                    tower_candidates.retain(|&idx| {
                        let server_idx = Self::resolve_watchtower_node(harness, idx);
                        towers
                            .get(idx)
                            .is_some_and(|t| *t.enabled.borrow() && t.actor.borrow().is_some())
                            && !self.has_active_node_fault_in(
                                server_idx,
                                &[FaultCategory::Watchtower, FaultCategory::Crash],
                            )
                    });
                    if let Some(idx) = tower_candidates.into_iter().choose(&mut self.rng) {
                        let use_wt_sqlite = !harness.watchtower_disks.is_empty()
                            && idx < harness.watchtower_disks.len()
                            && self.rng.random_ratio(1, 2);
                        if use_wt_sqlite {
                            let fault = match self.rng.random_range(0..4) {
                                0 => DiskFault::Busy,
                                1 => DiskFault::WriteIo,
                                2 => DiskFault::TornWrite,
                                _ => DiskFault::SyncIo,
                            };
                            harness.note(format_args!(
                                "chaos post-expiry watchtower-sqlite {} {fault:?} dur={dur_ms}ms",
                                NAMES[idx]
                            ));
                            coverage.arm("chaos:watchtower-sqlite");
                            let injection = Fault::WatchtowerSqlite {
                                node: idx,
                                fault,
                                batch: None,
                            }
                            .inject(harness)?;
                            self.active.push(Active {
                                target: Target::Node(Self::resolve_watchtower_node(harness, idx)),
                                ends: now + dur,
                                fault: injection,
                                label: "watchtower-sqlite",
                            });
                            watchtower_sqlite_armed = true;
                            armed_any = true;
                        } else if harness.chain.rbf_storm_remaining() == 0
                            && self.rng.random_ratio(1, 4)
                        {
                            harness.chain.arm_rbf_storm(1);
                            harness.note(format_args!(
                                "chaos post-expiry watchtower-rbf-storm {} (-1111)",
                                NAMES[idx]
                            ));
                            coverage.arm("chaos:watchtower-rbf-storm");
                            coverage.record_fired("chaos:watchtower-rbf-storm", 1);
                            armed_any = true;
                        } else {
                            let (request, fault) = match self.rng.random_range(0..5) {
                                0 => (
                                    None,
                                    ChainFault::Timeout(Duration::from_millis(
                                        self.rng.random_range(15..=35),
                                    )),
                                ),
                                1 => (None, ChainFault::IndexerLag(self.rng.random_range(1..=5))),
                                2 => (
                                    Some((
                                        crate::chain_fault::ChainEndpoint::Watchtower,
                                        "get_transactions_next_page",
                                    )),
                                    ChainFault::Timeout(Duration::from_millis(
                                        self.rng.random_range(15..=35),
                                    )),
                                ),
                                3 => (
                                    Some((
                                        crate::chain_fault::ChainEndpoint::Watchtower,
                                        "send_transaction",
                                    )),
                                    ChainFault::Timeout(Duration::from_millis(
                                        self.rng.random_range(15..=35),
                                    )),
                                ),
                                _ => {
                                    watchtower_chain_offline = true;
                                    (None, ChainFault::Offline)
                                }
                            };
                            harness.note(format_args!(
                                "chaos post-expiry watchtower-chain {} {fault:?} req={request:?} dur={dur_ms}ms",
                                NAMES[idx]
                            ));
                            coverage.arm("chaos:watchtower-chain");
                            let injection = Fault::WatchtowerChain {
                                node: idx,
                                request,
                                fault,
                            }
                            .inject(harness)?;
                            self.active.push(Active {
                                target: Target::Node(Self::resolve_watchtower_node(harness, idx)),
                                ends: now + dur,
                                fault: injection,
                                label: "watchtower-chain",
                            });
                            armed_any = true;
                        }
                        if let Some(actor) = harness
                            .watchtowers
                            .as_ref()
                            .and_then(|t| t.get(idx))
                            .and_then(|t| t.actor.borrow().clone())
                        {
                            let _ = crate::host::send(
                                &actor,
                                fnn::watchtower::WatchtowerMessage::PeriodicCheck,
                            );
                        }
                    }
                }
                // 2) Pair with `WatchtowerTxSent` (outliving any `Offline` burst by +600ms) on
                //    the force-closed channel, and/or node `Chain(IndexerLag)` + `CheckChannelsShutdown`.
                if let Some(channel) = focus_channel {
                    if let Some(&node) = focus_nodes.iter().choose(&mut self.rng) {
                        let already_has_wt_cut = self.cuts.iter().any(|c| {
                            c.node == node
                                && c.channel == channel
                                && matches!(c.point, ProtocolPoint::WatchtowerTxSent)
                        });
                        let channel_already_settled = harness
                            .channel(node, &channel)
                            .and_then(|st| st.get_funding_transaction_outpoint())
                            .and_then(|op| harness.chain.funding_spend(op.tx_hash().into()))
                            .is_some_and(|commit| harness.chain.commitment_spend(commit).is_some());
                        let wt_server = Self::resolve_watchtower_node(harness, node);
                        if !watchtower_chain_offline
                            && !watchtower_sqlite_armed
                            && !self
                                .has_active_node_fault_in(wt_server, &[FaultCategory::Watchtower])
                            && !channel_already_settled
                            && !already_has_wt_cut
                            && harness.node_available(node)
                            && self.cuts.len() < 3
                        {
                            let point = ProtocolPoint::WatchtowerTxSent;
                            let injection = Fault::ProtocolPause {
                                node,
                                channel,
                                point,
                                preceding_hits: 0,
                            }
                            .inject(harness)?;
                            coverage.arm("pause:WatchtowerTxSent");
                            self.cuts.push(Cut {
                                node,
                                channel,
                                watched_payment: None,
                                point,
                                expires: now + dur + Duration::from_millis(600),
                                fault: injection,
                                in_payment_wave: false,
                            });
                            armed_any = true;
                        }
                    }
                }
                if let Some(&node) = focus_nodes.iter().choose(&mut self.rng) {
                    let has_node_chain = self
                        .active
                        .iter()
                        .any(|a| a.target == Target::Node(node) && a.label == "chain-fault");
                    if !has_node_chain
                        && harness.node_available(node)
                        && self.rng.random_ratio(1, 2)
                    {
                        let fault = ChainFault::IndexerLag(self.rng.random_range(1..=4));
                        harness.note(format_args!(
                            "chaos post-expiry chain-fault {} {fault:?} dur={dur_ms}ms",
                            NAMES[node]
                        ));
                        coverage.arm("chaos:chain-fault");
                        let injection = Fault::Chain {
                            node,
                            request: None,
                            fault,
                        }
                        .inject(harness)?;
                        self.active.push(Active {
                            target: Target::Node(node),
                            ends: now + dur,
                            fault: injection,
                            label: "chain-fault",
                        });
                        if let Some(live) = harness
                            .nodes
                            .borrow()
                            .get(node)
                            .and_then(|slot| slot.node.as_ref())
                        {
                            let _ = crate::host::send(
                                &live.actor,
                                fnn::fiber::NetworkActorMessage::new_command(
                                    fnn::fiber::FiberActorCommand::CheckChannelsShutdown,
                                ),
                            );
                        }
                        armed_any = true;
                    }
                }
            }
            PostExpiryBurstKind::HoldExpire => {
                let mut candidates: Vec<usize> = focus_nodes
                    .iter()
                    .copied()
                    .filter(|&n| {
                        harness.node_available(n)
                            && harness.lsp_node != Some(n)
                            && self.protected_node != Some(n)
                    })
                    .collect();
                candidates.sort_unstable();
                candidates.dedup();
                if let Some(node) = candidates.into_iter().choose(&mut self.rng) {
                    let roll = self.rng.random_range(0..10);
                    if roll < 5
                        && self.online_node_count(harness) > 2
                        && self.node_can_fault_for(harness, node, FaultCategory::Crash)
                    {
                        self.crash(harness, coverage, node, now)?;
                        armed_any = true;
                    } else if roll < 7
                        && self.online_node_count(harness) > 2
                        && self.node_can_fault_for(harness, node, FaultCategory::Storage)
                        && harness.disks[node].fatal_hit().is_none()
                    {
                        let fault = if self.rng.random_ratio(1, 2) {
                            DiskFault::Busy
                        } else {
                            DiskFault::WriteIo
                        };
                        harness.note(format_args!(
                            "chaos post-expiry hold-expire sqlite {} {fault:?} dur={dur_ms}ms",
                            NAMES[node]
                        ));
                        coverage.arm("chaos:sqlite");
                        let injection = Fault::Sqlite {
                            node,
                            fault,
                            batch: None,
                        }
                        .inject(harness)?;
                        self.active.push(Active {
                            target: Target::Node(node),
                            ends: now + dur,
                            fault: injection,
                            label: "sqlite",
                        });
                        armed_any = true;
                    } else {
                        let peers: Vec<usize> = (0..harness.peers.len())
                            .filter(|&p| {
                                let pair = (node.min(p), node.max(p));
                                p != node
                                    && harness.link(node, p)
                                    && harness.node_available(p)
                                    && self.protected_node != Some(p)
                                    && self.protected_open != Some(pair)
                                    && !self
                                        .active
                                        .iter()
                                        .any(|w| w.target.conflicts_directed(node, p))
                            })
                            .collect();
                        if let Some(peer) = peers.into_iter().choose(&mut self.rng) {
                            harness.note(format_args!(
                                "chaos post-expiry partition {}->{} dur={dur_ms}ms",
                                NAMES[node], NAMES[peer]
                            ));
                            coverage.arm("chaos:partition");
                            let injection = Fault::Partition {
                                from: node,
                                to: peer,
                                one_way: true,
                            }
                            .inject(harness)?;
                            self.active.push(Active {
                                target: Target::DirectedLink(node, peer),
                                ends: now + dur,
                                fault: injection,
                                label: "partition",
                            });
                            armed_any = true;
                        }
                    }
                }
            }
        }

        if armed_any {
            let burst_end = now + dur;
            if let Some(wave) = self.payment_wave.as_mut() {
                match kind {
                    PostExpiryBurstKind::HoldExpire => wave.hold_expire_bursts += 1,
                    PostExpiryBurstKind::OnchainSweep => wave.onchain_sweep_bursts += 1,
                }
                wave.post_expiry_only_until = Some(
                    wave.post_expiry_only_until
                        .map_or(burst_end, |prev| prev.max(burst_end)),
                );
            }
            // Keep `stop` past `now` only for the duration of the burst without re-opening
            // full wave chaos (`post_expiry_only_until` suppresses `arm_payment_cut`/`batches`).
            self.stop = Some(self.stop.map_or(burst_end, |s| s.max(burst_end)));
            self.next = self.next.max(burst_end + Duration::from_millis(10));
            coverage.hit("chaos_post_expiry_burst_armed");
        }
        Ok(())
    }

    pub(in crate::scenario) fn quiescent(&self, now: Duration) -> bool {
        self.stop.is_some_and(|stop| now >= stop) && self.active.is_empty() && self.cuts.is_empty()
    }

    pub(in crate::scenario) fn active_fault_count(&self) -> usize {
        self.active
            .iter()
            .filter(|a| active_label_category(a.label).is_some())
            .count()
    }

    fn active_categories(&self) -> BTreeSet<FaultCategory> {
        let need_read_io = self.payment_wave.as_ref().is_some_and(|w| !w.read_io_fired);
        let mut categories: BTreeSet<FaultCategory> = self
            .active
            .iter()
            .filter_map(|a| {
                // Do not let background sqlite-batch-* windows starve general `DiskFault::ReadIo`
                // from being scheduled at least once per wave.
                if need_read_io && a.label.starts_with("sqlite-batch") {
                    return None;
                }
                active_label_category(a.label)
            })
            .collect();
        if !self.cuts.is_empty() {
            categories.insert(FaultCategory::ProtocolPause);
        }
        categories
    }

    pub(in crate::scenario) fn distinct_fired_categories(&self) -> usize {
        self.fired_categories.len()
    }

    fn online_node_count(&self, harness: &Harness) -> usize {
        (0..harness.peers.len())
            .filter(|&node| harness.node_available(node))
            .count()
    }

    pub(in crate::scenario) fn set_relays(&mut self, relays: BTreeSet<usize>) {
        self.relays = relays;
    }

    pub(in crate::scenario) fn advance(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
    ) -> Result<()> {
        let now = harness.elapsed();
        let mut index = 0;
        while index < self.active.len() {
            if self.active[index].ends <= now || self.active[index].fault.fatal_sqlite_hit(harness)
            {
                let active = self.active.remove(index);
                let hit = active.fault.hit(harness);
                if hit {
                    match &active.fault {
                        Injection::Sqlite {
                            fault: DiskFault::ReadIo,
                            ..
                        } => coverage.hit("chaos:sqlite:ReadIo"),
                        Injection::WatchtowerSqlite { fault, .. }
                            if !matches!(fault, DiskFault::Busy | DiskFault::Locked) =>
                        {
                            coverage.hit("chaos:watchtower-sqlite-fatal");
                        }
                        Injection::Partition { one_way: true, .. }
                            if active.label == "eclipse-partition" =>
                        {
                            coverage.hit("chaos:eclipse-one-way");
                        }
                        _ => {}
                    }
                }
                let crashed_node = match active.fault {
                    Injection::Crash(node) if harness.disks[node].fatal_hit().is_none() => {
                        Some(node)
                    }
                    _ => None,
                };
                active.fault.heal(harness);
                // R10-B2: With 35% probability on crash recovery, arm a short-lived transient
                // Busy/Locked SQLite fault on startup-reconciliation prefixes immediately after
                // `world.bounce(node)` so the restarting node's startup reconciliation runs under
                // real storage contention.
                if let Some(node) = crashed_node {
                    let already_armed = self.active.iter().any(|a| {
                        a.target == Target::Node(node) && a.label == "startup-reconcile-sqlite"
                    });
                    if self.payment_wave.is_some()
                        && self.stop.is_none_or(|stop| now < stop)
                        && self
                            .payment_wave
                            .as_ref()
                            .is_none_or(|w| w.post_expiry_only_until.is_none_or(|u| now >= u))
                        && !already_armed
                        && self.protected_node != Some(node)
                        && !self
                            .protected_open
                            .is_some_and(|(a, b)| node == a || node == b)
                        && harness.disks[node].fatal_hit().is_none()
                        && !self.has_active_node_fault_in(
                            node,
                            &[FaultCategory::Crash, FaultCategory::Storage],
                        )
                        && self
                            .storage_chaos_rng
                            .as_mut()
                            .is_some_and(|rng| rng.random_ratio(7, 20))
                    {
                        // Use `DiskFault::Busy` (retried by SQLite `busy_timeout` during
                        // `open_store_with_migration` & startup reconciliation) rather than
                        // `DiskFault::Locked`, which returns an immediate non-retried
                        // `SQLITE_LOCKED` error from `open_store_with_migration`.
                        let fault = DiskFault::Busy;
                        harness.note(format_args!(
                            "chaos startup-reconcile-sqlite {} {fault:?}",
                            NAMES[node]
                        ));
                        coverage.arm("chaos:startup-reconcile-sqlite");
                        let sqlite_fault = Fault::Sqlite {
                            node,
                            fault,
                            batch: None,
                        };
                        if let Ok(injection) = sqlite_fault.inject(harness) {
                            self.active.push(Active {
                                target: Target::Node(node),
                                ends: now + Duration::from_millis(60),
                                fault: injection,
                                label: "startup-reconcile-sqlite",
                            });
                        }
                    }
                }
                if hit {
                    if let Some(category) = active_label_category(active.label) {
                        self.fired_categories.insert(category);
                    }
                    if let Some(batch_idx) = batch_label_index(active.label) {
                        coverage.hit(format!("chaos:{}", active.label));
                        if let Some(wave) = self.payment_wave.as_mut() {
                            wave.batch_hits[batch_idx] += 1;
                            wave.batch_cooldown_until[batch_idx] = now + Duration::from_millis(25);
                        }
                    }
                    if active.label == "chain-fault" {
                        coverage.hit("in_wave_ckb_chain_fault");
                        coverage.hit("in_wave_node_ckb_chain_fault");
                    } else if active.label == "watchtower-chain" {
                        coverage.hit("in_wave_ckb_chain_fault");
                    }
                    if active.label == "tower-rpc-create-preimage-drop" {
                        coverage.record_fired("chaos:tower-create-preimage-drop-on-settle", 1);
                        coverage.record_fired("chaos:tower-rpc", 1);
                        coverage.hit("chaos:tower-create-preimage-drop-on-settle");
                    } else if active.label.starts_with("tower-rpc-") {
                        coverage.record_fired("chaos:tower-rpc", 1);
                        coverage.hit(format!("chaos:{}", active.label));
                    } else if !matches!(
                        active.label,
                        "eclipse-partition-link"
                            | "bisection-partition-link"
                            | "opening-chain-timeout"
                    ) {
                        coverage.record_fired(format!("chaos:{}", active.label), 1);
                        if matches!(
                            active.label,
                            "asymmetric_partition" | "frame_replay" | "wal_torn_write"
                        ) {
                            coverage.hit(active.label);
                        }
                    }
                } else {
                    if let Some(batch_idx) = batch_label_index(active.label) {
                        if let Some(wave) = self.payment_wave.as_mut() {
                            wave.batch_cooldown_until[batch_idx] = now + Duration::from_millis(40);
                        }
                    }
                    // Speculative directional/traffic-gated windows (`link-clog`,
                    // `corrupt-wire-bytes`, `freeze-node`, `asymmetric_partition`,
                    // `frame_replay`, `wal_torn_write`) disarm cleanly when no matching frame,
                    // WAL write, or actor message crossed during the short window so
                    // `--assert-coverage` stays 100% honest without false vacuity failures.
                    if matches!(
                        active.label,
                        "link-clog"
                            | "corrupt-wire-bytes"
                            | "freeze-node"
                            | "asymmetric_partition"
                            | "frame_replay"
                            | "wal_torn_write"
                    ) {
                        coverage.disarm(format!("chaos:{}", active.label));
                    }
                }
                if matches!(
                    active.label,
                    "blackhole" | "adv-delay-ooo" | "opening-drop-announcement"
                ) && hit
                {
                    if let Target::Link(a, b) = active.target {
                        harness.reset_link(a, b);
                    }
                }
                if active.label == "crash"
                    && self.stop.is_none_or(|stop| now < stop)
                    && self
                        .payment_wave
                        .as_ref()
                        .is_none_or(|w| w.post_expiry_only_until.is_none_or(|u| now >= u))
                    && self.rng.random_ratio(1, 3)
                {
                    if let Target::Node(node) = active.target {
                        let has_reest = self
                            .cuts
                            .iter()
                            .any(|c| matches!(c.point, ProtocolPoint::ReestablishBeforePersist));
                        if !has_reest && self.cuts.len() >= 3 {
                            if let Some(evict_idx) = self.cuts.iter().position(|c| {
                                !is_tier1_payment_cut(c.point)
                                    && !matches!(c.point, ProtocolPoint::ReestablishBeforePersist)
                            }) {
                                self.evict_cut(harness, coverage, evict_idx);
                            }
                        }
                        if !has_reest && self.cuts.len() < 3 {
                            if let Some(channel) = find_channel_for_restarting_node(harness, node) {
                                self.arm_extra_cut(
                                    harness,
                                    coverage,
                                    node,
                                    channel,
                                    ProtocolPoint::ReestablishBeforePersist,
                                    0,
                                    now + Duration::from_secs(3),
                                )?;
                            }
                        }
                    }
                }
                harness.note(format_args!("chaos end {} hit={hit}", active.label));
            } else {
                index += 1;
            }
        }

        let healing = self.stop.is_some_and(|stop| now >= stop);
        let mut cut_idx = 0;
        while cut_idx < self.cuts.len() {
            let cut = &self.cuts[cut_idx];
            let reached = cut.fault.hit(harness);
            // The close hooks are reached after enqueueing a broadcast. Let CKB accept
            // the transaction while the channel actor is still paused before crashing it.
            let hit = reached
                && (!matches!(
                    cut.point,
                    ProtocolPoint::ForceCloseBroadcastBeforePersist
                        | ProtocolPoint::CoopCloseBroadcastBeforePersist
                ) || harness
                    .channel(cut.node, &cut.channel)
                    .and_then(|state| state.get_funding_transaction_outpoint())
                    .is_some_and(|outpoint| harness.chain.confirmed_spend(&outpoint).is_some()));
            let pending_on_cut = reached
                || match cut.point {
                    ProtocolPoint::ForwardFulfill => harness
                        .channel(cut.node, &cut.channel)
                        .is_some_and(|state| {
                            state
                                .tlc_state
                                .offered_tlcs
                                .tlcs
                                .iter()
                                .chain(state.session.remove_effects.iter().map(|(tlc, _)| tlc))
                                .any(|tlc| {
                                    tlc.forwarding_tlc.is_some()
                                        && !matches!(
                                            tlc.removed_reason,
                                            Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(
                                                _
                                            ))
                                        )
                                })
                        }),
                    ProtocolPoint::CommitmentAck
                    | ProtocolPoint::CommitmentSignedPersisted
                    | ProtocolPoint::RemoveConfirmedBeforeRelay
                    | ProtocolPoint::InboundCommittedBeforeApplyAdd => harness
                        .channel(cut.node, &cut.channel)
                        .is_some_and(|state| {
                            state.any_tlc_pending() || state.tlc_state.waiting_ack
                        }),
                    ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
                    | ProtocolPoint::AttemptPreimagePersistedBeforeSession
                    | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck => harness
                        .channel(cut.node, &cut.channel)
                        .is_some_and(|state| {
                            state
                                .tlc_state
                                .offered_tlcs
                                .tlcs
                                .iter()
                                .chain(state.session.remove_effects.iter().map(|(tlc, _)| tlc))
                                .any(|tlc| {
                                    tlc.attempt_id.is_some()
                                        && tlc.forwarding_tlc.is_none()
                                        && !matches!(
                                            tlc.removed_reason,
                                            Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(
                                                _
                                            ))
                                        )
                                })
                        }),
                    ProtocolPoint::ReestablishBeforePersist => harness
                        .channel(cut.node, &cut.channel)
                        .is_none_or(|state| state.reestablishing),
                    ProtocolPoint::HoldTlcSettledBeforeRelay
                    | ProtocolPoint::InvoiceMarkedReceived
                    | ProtocolPoint::ShutdownPersistedBeforeSend
                    | ProtocolPoint::ClosingSignedPersisted
                    | ProtocolPoint::CoopCloseBroadcastBeforePersist
                    | ProtocolPoint::ForceCloseBroadcastBeforePersist
                    | ProtocolPoint::WatchtowerTxSent => true,
                    ProtocolPoint::PeerFailRecordedBeforeAck => harness
                        .channel(cut.node, &cut.channel)
                        .is_some_and(|state| {
                            payment_cut_target_for_channel(&state, cut.point)
                                || state
                                    .tlc_state
                                    .offered_tlcs
                                    .tlcs
                                    .iter()
                                    .any(|tlc| tlc.removed_reason.is_none())
                        }),
                    ProtocolPoint::ForwardRemoveFail => harness
                        .channel(cut.node, &cut.channel)
                        .is_some_and(|state| {
                            payment_cut_target_for_channel(&state, cut.point)
                                || state.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                                    tlc.forwarding_tlc.is_some() && tlc.removed_reason.is_none()
                                })
                        }),
                    _ => false,
                };
            if hit || ((healing || cut.in_payment_wave) && !pending_on_cut) || cut.expires <= now {
                let cut = self.cuts.remove(cut_idx);
                let is_external_wt_cut = matches!(cut.point, ProtocolPoint::WatchtowerTxSent)
                    && harness
                        .watchtowers
                        .as_ref()
                        .and_then(|towers| towers.get(cut.node))
                        .is_some_and(|t| t.mode == TowerMode::External);
                let target_alive = if is_external_wt_cut {
                    harness
                        .watchtowers
                        .as_ref()
                        .and_then(|towers| {
                            let server_idx = towers.get(cut.node)?.server_index();
                            towers.get(server_idx)
                        })
                        .is_some_and(|t| t.actor.borrow().is_some())
                } else {
                    harness.node_available(cut.node)
                };
                if hit && target_alive {
                    self.fired_categories.insert(FaultCategory::ProtocolPause);
                    if let Some(wave) = self.payment_wave.as_mut().filter(|_| cut.in_payment_wave) {
                        wave.cut_hits += 1;
                        if let Some(idx) = payment_point_index(cut.point) {
                            wave.point_hits[idx] += 1;
                        }
                    }
                    let key = format!("pause:{:?}", cut.point);
                    coverage.hit(key.clone());
                    coverage.record_fired(key, 1);
                    harness.note(format_args!(
                        "chaos hit {:?} node={} channel={}",
                        cut.point, NAMES[cut.node], cut.channel
                    ));
                    if matches!(cut.point, ProtocolPoint::WatchtowerTxSent)
                        && harness
                            .watchtowers
                            .as_ref()
                            .is_some_and(|towers| towers[cut.node].mode == TowerMode::External)
                    {
                        let server_idx = harness
                            .watchtowers
                            .as_ref()
                            .and_then(|towers| towers.get(cut.node))
                            .map_or(cut.node, |t| t.server_index());
                        let power_loss = self.rng.random_ratio(2, 5);
                        if power_loss && server_idx < harness.watchtower_disks.len() {
                            let _ = harness.watchtower_disks[server_idx].begin_power_loss();
                            harness.crash_watchtower(server_idx);
                            let _ = harness.watchtower_disks[server_idx].complete_power_loss();
                            if harness.watchtower_disks[server_idx].armed().is_none()
                                && harness.watchtower_disks[server_idx].hit().is_none()
                            {
                                harness.watchtower_disks[server_idx].clear();
                            }
                            coverage.hit("chaos:watchtower-power-loss-wal-crash");
                        } else {
                            harness.crash_watchtower(server_idx);
                            if server_idx < harness.watchtower_disks.len()
                                && harness.watchtower_disks[server_idx].armed().is_none()
                                && harness.watchtower_disks[server_idx].hit().is_none()
                            {
                                harness.watchtower_disks[server_idx].clear();
                            }
                        }
                        harness.restart_watchtower(server_idx);
                    } else {
                        self.crash(harness, coverage, cut.node, now)?;
                    }
                } else {
                    if let Some(payment_hash) = cut.watched_payment {
                        // Only disarm when the node is live and we can positively observe that
                        // the target transition did not occur; never silently disarm when the
                        // node is crashed/offline (`store` Err), which could hide a broken hook.
                        let should_have_fired = match harness.store(cut.node) {
                            Err(_) => true,
                            Ok(store) => match cut.point {
                                ProtocolPoint::ForwardFulfill => {
                                    store.get_preimage(&payment_hash).is_some()
                                }
                                ProtocolPoint::InvoiceMarkedReceived => matches!(
                                    store.get_invoice_status(&payment_hash),
                                    Some(CkbInvoiceStatus::Received | CkbInvoiceStatus::Paid)
                                ),
                                ProtocolPoint::HoldTlcSettledBeforeRelay => {
                                    store.get_invoice_status(&payment_hash)
                                        == Some(CkbInvoiceStatus::Paid)
                                }
                                _ => {
                                    store.get_persisted_payment_status(
                                        fnn::fiber_types::PaymentSessionKey::from(payment_hash),
                                    ) == Some(fnn::fiber::PaymentStatus::Success)
                                }
                            },
                        };
                        if !should_have_fired {
                            coverage.disarm(format!("pause:{:?}", cut.point));
                        }
                    }
                }
                cut.fault.heal(harness);
            } else {
                cut_idx += 1;
            }
        }
        if !healing
            && self.payment_wave.as_ref().is_some_and(|wave| {
                now >= wave.wave_start && wave.post_expiry_only_until.is_none_or(|u| now >= u)
            })
        {
            let need_cut = self.category_enabled(FaultCategory::ProtocolPause)
                && self
                    .payment_wave
                    .as_ref()
                    .is_some_and(|wave| self.cuts.len() < 3 && wave.cut_hits < wave.cut_limit);
            let active_batches = self
                .active
                .iter()
                .filter(|a| batch_label_index(a.label).is_some())
                .count();
            let need_batch = self.category_enabled(FaultCategory::Storage)
                && self.payment_wave.as_ref().is_some_and(|wave| {
                    active_batches < 2 && wave.total_batch_hits() < PAYMENT_BATCH_TOTAL_LIMIT
                });
            let snapshot_due = self.payment_wave.as_mut().is_some_and(|wave| {
                wave.snapshot_ticks = wave.snapshot_ticks.saturating_add(1);
                !wave.large_wave || wave.snapshot_ticks.is_multiple_of(2)
            });
            if (need_cut || need_batch) && snapshot_due {
                let snapshot = LiveMeshSnapshot::capture(harness);
                if need_cut {
                    self.arm_payment_cut(harness, coverage, now, &snapshot)?;
                }
                if need_batch {
                    self.arm_payment_batches(harness, coverage, now, &snapshot)?;
                }
            }
        }
        if healing
            || now < self.next
            || self
                .opening_deadline
                .is_some_and(|deadline| now >= deadline)
        {
            return Ok(());
        }
        let interval = if self.payment_wave.is_some() {
            20..=45
        } else if self.gentle_funding {
            140..=280
        } else {
            35..=85
        };
        self.next = now + Duration::from_millis(self.rng.random_range(interval));

        if self.payment_wave.is_some() {
            const DECK_CATS: [FaultCategory; 7] = [
                FaultCategory::Crash,
                FaultCategory::Partition,
                FaultCategory::Storage,
                FaultCategory::NetworkFrame,
                FaultCategory::Mailbox,
                FaultCategory::Chain,
                FaultCategory::Watchtower,
            ];
            let profile = self.profile;
            let profile_weight = |cat: FaultCategory| -> u64 {
                match (profile, cat) {
                    (FaultProfile::Balanced, _) => 1,
                    (FaultProfile::WatchtowerHostile, FaultCategory::Watchtower) => 3,
                    (
                        FaultProfile::WatchtowerHostile,
                        FaultCategory::Chain | FaultCategory::Storage,
                    ) => 2,
                    (FaultProfile::WatchtowerHostile, _) => 1,
                    (FaultProfile::RelayCrashStorm, FaultCategory::Crash) => 3,
                    (
                        FaultProfile::RelayCrashStorm,
                        FaultCategory::Partition
                        | FaultCategory::Storage
                        | FaultCategory::NetworkFrame,
                    ) => 2,
                    (FaultProfile::RelayCrashStorm, _) => 1,
                    (FaultProfile::ChainReorgStress, FaultCategory::Chain) => 3,
                    (
                        FaultProfile::ChainReorgStress,
                        FaultCategory::Watchtower | FaultCategory::Crash,
                    ) => 2,
                    (FaultProfile::ChainReorgStress, _) => 1,
                }
            };
            let target_concurrency = self.rng.random_range(3..=5);
            let mut launched_this_tick = 0usize;
            while self.active_fault_count() < target_concurrency && launched_this_tick < 3 {
                let active_cats = self.active_categories();
                // True weighted sampling without replacement honoring full Groce `groce_weights`
                // multiplied by the seed's `FaultProfile` weights.
                let mut remaining: Vec<(FaultCategory, u64)> = DECK_CATS
                    .into_iter()
                    .filter(|&cat| self.category_enabled(cat))
                    .map(|cat| (cat, self.groce_weights[cat.index()] * profile_weight(cat)))
                    .collect();
                let mut deck = Vec::with_capacity(remaining.len());
                while !remaining.is_empty() {
                    let weights: Vec<u64> = remaining.iter().map(|&(_, w)| w).collect();
                    let pick = self.rng.choose_weighted(&weights);
                    deck.push(remaining.swap_remove(pick).0);
                }
                // Prefer categories not currently active so concurrent faults span diverse
                // failure domains, while allowing non-Balanced profiles to stack their signature
                // stress category 40% of the time.
                let primary_stack = match self.profile {
                    FaultProfile::Balanced => None,
                    FaultProfile::WatchtowerHostile => Some(FaultCategory::Watchtower),
                    FaultProfile::RelayCrashStorm => Some(FaultCategory::Crash),
                    FaultProfile::ChainReorgStress => Some(FaultCategory::Chain),
                }
                .filter(|_| self.rng.random_ratio(2, 5));
                let mut ordered = Vec::with_capacity(deck.len());
                if let Some(primary) = primary_stack {
                    if deck.contains(&primary) {
                        ordered.push(primary);
                    }
                }
                for &cat in &deck {
                    if !active_cats.contains(&cat) && !ordered.contains(&cat) {
                        ordered.push(cat);
                    }
                }
                for &cat in &deck {
                    if active_cats.contains(&cat) && !ordered.contains(&cat) {
                        ordered.push(cat);
                    }
                }
                let mut fired = false;
                for category in ordered {
                    if self.launch_category_fault(category, harness, coverage, now)? {
                        self.launched += 1;
                        launched_this_tick += 1;
                        fired = true;
                        break;
                    }
                }
                if !fired {
                    break;
                }
            }
            return Ok(());
        }

        let storage_ratio = if self.profile == FaultProfile::RelayCrashStorm {
            (1, 4)
        } else {
            (1, 10)
        };
        if self.launched > 1
            && self.category_enabled(FaultCategory::Storage)
            && self
                .storage_chaos_rng
                .as_mut()
                .is_some_and(|rng| rng.random_ratio(storage_ratio.0, storage_ratio.1))
            && self.launch_storage_fault(harness, coverage, now)?
        {
            self.launched += 1;
            return Ok(());
        }

        if self.launched > 0
            && self.category_enabled(FaultCategory::NetworkFrame)
            && self
                .adversarial_rng
                .as_mut()
                .is_some_and(|rng| rng.random_ratio(1, 3))
            && self.launch_adversarial(harness, coverage, now)?
        {
            self.launched += 1;
            return Ok(());
        }

        let action = if self.launched == 0 && self.category_enabled(FaultCategory::Crash) {
            // Even a short startup exercises recovery when Crash is enabled.
            0
        } else {
            self.rng.random_range(0..=4)
        };
        let action_cat = match action {
            0 | 1 => FaultCategory::Crash,
            2 => FaultCategory::Partition,
            3 => FaultCategory::NetworkFrame,
            _ => FaultCategory::Mailbox,
        };
        if self.category_enabled(action_cat) {
            let _ = self.launch_legacy_action(action, harness, coverage, now)?;
        }
        Ok(())
    }

    fn launch_category_fault(
        &mut self,
        category: FaultCategory,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        match category {
            FaultCategory::Watchtower => self.launch_tower_fault(harness, coverage, now),
            FaultCategory::Chain => self.launch_chain_fault(harness, coverage, now),
            FaultCategory::Storage => self.launch_storage_fault(harness, coverage, now),
            FaultCategory::Crash => {
                if self.launched >= 2
                    && self.online_node_count(harness) >= 3
                    && self.rng.random_ratio(1, 4)
                    && self.launch_freeze_node(harness, coverage, now)?
                {
                    return Ok(true);
                }
                if self.launched >= 2
                    && self.online_node_count(harness) >= 4
                    && self.rng.random_ratio(1, 3)
                    && self.launch_correlated_multi_crash(harness, coverage, now)?
                {
                    return Ok(true);
                }
                if self.online_node_count(harness) < 3 {
                    return Ok(false);
                }
                let relay = !self.relays.is_empty() && self.rng.random_ratio(3, 5);
                let mut candidates = (0..harness.peers.len())
                    .filter(|&node| {
                        self.node_can_fault(harness, node)
                            && (!relay || self.relays.contains(&node))
                    })
                    .collect::<Vec<_>>();
                if candidates.is_empty() {
                    candidates = (0..harness.peers.len())
                        .filter(|&node| self.node_can_fault(harness, node))
                        .collect();
                }
                if !candidates.is_empty() {
                    // Write-Biased Crash: nodes with unsynced dirty SQLite bytes OR active WAL
                    // write activity since the previous Chaos tick receive 8x crash weight.
                    let dirty_flags: Vec<bool> = candidates
                        .iter()
                        .map(|&n| harness.disks[n].has_active_or_unsynced_writes())
                        .collect();
                    let weights: Vec<u64> = dirty_flags
                        .iter()
                        .map(|&dirty| if dirty { 8 } else { 1 })
                        .collect();
                    let pick = self.rng.choose_weighted(&weights);
                    let node = candidates[pick];
                    if dirty_flags[pick] {
                        coverage.hit("chaos:write-biased-crash");
                    }
                    self.crash(harness, coverage, node, now)?;
                    return Ok(true);
                }
                Ok(false)
            }
            FaultCategory::Partition => {
                if self.launched >= 1 {
                    let need_nontransitive = self
                        .payment_wave
                        .as_ref()
                        .is_some_and(|w| !w.nontransitive_fired);
                    if need_nontransitive
                        && self.launch_nontransitive_partition(harness, coverage, now)?
                    {
                        return Ok(true);
                    }
                    let roll = self
                        .eclipse_rng
                        .as_mut()
                        .map(|rng| rng.random_range(0..10u8));
                    if matches!(roll, Some(0..=1))
                        && self.launch_bisection_partition(harness, coverage, now)?
                    {
                        return Ok(true);
                    }
                    if matches!(roll, Some(2..=3))
                        && self.launch_eclipse_partition(harness, coverage, now)?
                    {
                        return Ok(true);
                    }
                    if matches!(roll, Some(4..=5))
                        && self.launch_nontransitive_partition(harness, coverage, now)?
                    {
                        return Ok(true);
                    }
                    if matches!(roll, Some(6..=7))
                        && self.launch_asymmetric_partition(harness, coverage, now)?
                    {
                        return Ok(true);
                    }
                }
                self.launch_legacy_action(2, harness, coverage, now)
            }
            FaultCategory::Mailbox => self.launch_legacy_action(4, harness, coverage, now),
            FaultCategory::NetworkFrame => {
                if self.launched > 0
                    && self
                        .adversarial_rng
                        .as_mut()
                        .is_some_and(|rng| rng.random_ratio(1, 3))
                    && self.launch_adversarial(harness, coverage, now)?
                {
                    return Ok(true);
                }
                self.launch_legacy_action(3, harness, coverage, now)
            }
            FaultCategory::ProtocolPause => Ok(false),
        }
    }

    fn launch_legacy_action(
        &mut self,
        action: u32,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        if action <= 1 {
            if self.online_node_count(harness) < 3 {
                return Ok(false);
            }
            let relay = action == 1 && !self.relays.is_empty();
            let candidates = (0..harness.peers.len())
                .filter(|&node| {
                    self.node_can_fault(harness, node) && (!relay || self.relays.contains(&node))
                })
                .collect::<Vec<_>>();
            if let Some(node) = candidates.into_iter().choose(&mut self.rng) {
                self.crash(harness, coverage, node, now)?;
                self.launched += 1;
                return Ok(true);
            }
            return Ok(false);
        }

        if action == 4 {
            let busy_nodes: Vec<usize> = (0..harness.peers.len())
                .filter(|&node| {
                    self.node_can_fault_for(harness, node, FaultCategory::Mailbox)
                        && !harness.is_node_frozen(node)
                        && node_has_active_traffic(harness, node)
                })
                .collect();
            if let Some(node) = busy_nodes.into_iter().choose(&mut self.rng) {
                let delay_ms = self.rng.random_range(25..=65);
                let length = delay_ms * 3;
                // 50% target an individual child actor (e.g. ChannelActor) so sibling channels
                // keep progressing while one actor stalls; 50% target the whole NetworkActor.
                let child_target = if self.rng.random_ratio(1, 2) {
                    let nodes = harness.nodes.borrow();
                    let mut children: Vec<_> = nodes[node]
                        .node
                        .as_ref()
                        .map(|live| live.actor.get_cell().get_children())
                        .unwrap_or_default();
                    children.sort_by_key(|c| c.get_id().pid());
                    children.into_iter().choose(&mut self.rng)
                } else {
                    None
                };
                let (target, label) = match child_target {
                    Some(cell) => (MailboxTarget::Actor(cell), "mailbox-actor"),
                    None => (MailboxTarget::Network(node), "mailbox"),
                };
                harness.note(format_args!(
                    "chaos {label} {} delay={delay_ms}ms duration={length}ms",
                    NAMES[node]
                ));
                coverage.arm(format!("chaos:{label}"));
                let injection = Fault::Mailbox {
                    target,
                    delay: Duration::from_millis(delay_ms),
                }
                .inject(harness)?;
                self.active.push(Active {
                    target: Target::Node(node),
                    ends: now + Duration::from_millis(length),
                    fault: injection,
                    label,
                });
                self.launched += 1;
                return Ok(true);
            }
            return Ok(false);
        }

        let directed_links = harness
            .links
            .keys()
            .copied()
            .filter(|&(from, to)| {
                let (a, b) = (from.min(to), from.max(to));
                harness.link(a, b)
                    && self.protected_open != Some((a, b))
                    && self.protected_node != Some(a)
                    && self.protected_node != Some(b)
                    && !self
                        .active
                        .iter()
                        .any(|window| window.target.conflicts_directed(from, to))
            })
            .collect::<Vec<_>>();
        let active_links: Vec<_> = directed_links
            .iter()
            .copied()
            .filter(|&(from, to)| link_has_active_traffic(harness, from.min(to), from.max(to)))
            .collect();
        let chosen = if action == 3 && !active_links.is_empty() {
            active_links.into_iter().choose(&mut self.rng)
        } else {
            directed_links.into_iter().choose(&mut self.rng)
        };
        let Some((from, to)) = chosen else {
            return Ok(false);
        };
        let (a, b) = (from.min(to), from.max(to));
        let unordered_clear = !self
            .active
            .iter()
            .any(|window| window.target.touches_unordered_link(a, b));
        let delay = self.long_delay_rng.as_mut().and_then(|rng| {
            rng.random_ratio(1, 4).then(|| {
                let after = rng.random_range(0..3);
                super::sample_long_delay(rng, after)
            })
        });
        let link_busy = link_has_active_traffic(harness, a, b);
        let prefer_tcp_chunking = action == 3
            && self
                .payment_wave
                .as_ref()
                .is_some_and(|w| !w.tcp_chunking_fired);
        let sample_chunk_size = |rng: &mut SimPrng| {
            // 50% header-splitting (1..=3 bytes splits the 4-byte length prefix), 50% body-splitting.
            if rng.random_ratio(1, 2) {
                rng.random_range(1..=3)
            } else {
                rng.random_range(5..=29)
            }
        };
        let (fault, label, length) = match (action, delay) {
            (_, Some(rule)) if link_busy => {
                self.long_delay_rng = None;
                (
                    Fault::DelayPeerFrame { from, to, rule },
                    "delay-frame",
                    rule.duration.as_millis() as u64,
                )
            }
            (2, _) => (
                Fault::Partition {
                    from,
                    to,
                    one_way: if unordered_clear {
                        self.rng.random()
                    } else {
                        true
                    },
                },
                "partition",
                self.rng.random_range(25..=120),
            ),
            (3, _) if prefer_tcp_chunking => {
                if let Some(wave) = self.payment_wave.as_mut() {
                    wave.tcp_chunking_fired = true;
                }
                (
                    Fault::TcpChunking {
                        from,
                        to,
                        chunk_size: sample_chunk_size(&mut self.rng),
                    },
                    "tcp-chunking",
                    self.rng.random_range(120..=240),
                )
            }
            (3, _) if link_busy => match self.rng.random_range(0..11) {
                0 => (
                    Fault::Tcp {
                        from,
                        to,
                        fault: TcpFault::MidFrameEof,
                        reconnect: false,
                    },
                    "tcp-midframe-eof",
                    self.rng.random_range(120..=260),
                ),
                1 => (
                    Fault::Tcp {
                        from,
                        to,
                        fault: TcpFault::Read,
                        reconnect: false,
                    },
                    "tcp-read-err",
                    self.rng.random_range(100..=220),
                ),
                2 => (
                    Fault::Tcp {
                        from,
                        to,
                        fault: TcpFault::Write,
                        reconnect: false,
                    },
                    "tcp-write-err",
                    self.rng.random_range(100..=220),
                ),
                3 => (
                    Fault::Writer { from, to },
                    "tcp-writer-pause",
                    self.rng.random_range(60..=160),
                ),
                4 if unordered_clear => (
                    Fault::Tcp {
                        from: a.min(b),
                        to: a.max(b),
                        fault: TcpFault::Dial,
                        reconnect: true,
                    },
                    "tcp-dial-err",
                    self.rng.random_range(80..=180),
                ),
                4 => (
                    Fault::Tcp {
                        from,
                        to,
                        fault: TcpFault::Write,
                        reconnect: false,
                    },
                    "tcp-write-err",
                    self.rng.random_range(100..=220),
                ),
                5 => {
                    if let Some(wave) = self.payment_wave.as_mut() {
                        wave.tcp_chunking_fired = true;
                    }
                    (
                        Fault::TcpChunking {
                            from,
                            to,
                            chunk_size: sample_chunk_size(&mut self.rng),
                        },
                        "tcp-chunking",
                        self.rng.random_range(100..=220),
                    )
                }
                6 => (
                    Fault::IdleTimeout {
                        from,
                        to,
                        timeout: Duration::from_millis(self.rng.random_range(20..=50)),
                    },
                    "tcp-idle-timeout",
                    self.rng.random_range(120..=240),
                ),
                7 => {
                    let gfault = match self.rng.random_range(0..5) {
                        0 => crate::host::GossipLinkFault::DropFrame,
                        1 => crate::host::GossipLinkFault::DelayFrame(Duration::from_millis(
                            self.rng.random_range(20..=80),
                        )),
                        2 => crate::host::GossipLinkFault::PartialFrameEof,
                        _ => crate::host::GossipLinkFault::Blackhole,
                    };
                    (
                        Fault::GossipLink {
                            from,
                            to,
                            fault: gfault,
                        },
                        "gossip-link",
                        self.rng.random_range(120..=260),
                    )
                }
                8 => {
                    let clog_ms = self.rng.random_range(60..=180);
                    (
                        Fault::ClogLink {
                            from,
                            to,
                            duration: Duration::from_millis(clog_ms),
                        },
                        "link-clog",
                        clog_ms,
                    )
                }
                9 if self
                    .payment_wave
                    .as_ref()
                    .is_none_or(|w| w.corrupt_wire_count < 4) =>
                {
                    if let Some(wave) = self.payment_wave.as_mut() {
                        wave.corrupt_wire_count += 1;
                    }
                    let mode = match self.rng.random_range(0..3) {
                        0 => crate::host::CorruptBytesMode::BitFlip,
                        1 => crate::host::CorruptBytesMode::ZeroSlice,
                        _ => crate::host::CorruptBytesMode::Shuffle,
                    };
                    let corrupt_seed = self.rng.next_u64();
                    (
                        Fault::CorruptWireBytes {
                            from,
                            to,
                            mode,
                            seed: corrupt_seed,
                        },
                        "corrupt-wire-bytes",
                        self.rng.random_range(140..=260),
                    )
                }
                9 => {
                    let clog_ms = self.rng.random_range(80..=200);
                    (
                        Fault::ClogLink {
                            from,
                            to,
                            duration: Duration::from_millis(clog_ms),
                        },
                        "link-clog",
                        clog_ms,
                    )
                }
                _ => (
                    Fault::DropPeerFrame {
                        from,
                        to,
                        rule: FrameLoss::After(0),
                    },
                    "drop-frame",
                    self.rng.random_range(120..=260),
                ),
            },
            (3, _) => match self.rng.random_range(0..3) {
                0 => (
                    Fault::IdleTimeout {
                        from,
                        to,
                        timeout: Duration::from_millis(self.rng.random_range(20..=50)),
                    },
                    "tcp-idle-timeout",
                    self.rng.random_range(120..=220),
                ),
                1 => {
                    if let Some(wave) = self.payment_wave.as_mut() {
                        wave.tcp_chunking_fired = true;
                    }
                    (
                        Fault::TcpChunking {
                            from,
                            to,
                            chunk_size: sample_chunk_size(&mut self.rng),
                        },
                        "tcp-chunking",
                        self.rng.random_range(120..=220),
                    )
                }
                _ => {
                    let gfault = match self.rng.random_range(0..5) {
                        0 => crate::host::GossipLinkFault::DropFrame,
                        1 => crate::host::GossipLinkFault::DelayFrame(Duration::from_millis(
                            self.rng.random_range(20..=80),
                        )),
                        2 => crate::host::GossipLinkFault::PartialFrameEof,
                        _ => crate::host::GossipLinkFault::Blackhole,
                    };
                    (
                        Fault::GossipLink {
                            from,
                            to,
                            fault: gfault,
                        },
                        "gossip-link",
                        self.rng.random_range(120..=240),
                    )
                }
            },
            _ if unordered_clear => (Fault::Disconnect(from, to), "disconnect", 15),
            _ => return Ok(false),
        };
        harness.note(format_args!(
            "chaos {label} {}->{} duration={length}ms",
            NAMES[from], NAMES[to]
        ));
        coverage.arm(format!("chaos:{label}"));
        let target = if matches!(
            fault,
            Fault::Disconnect(..)
                | Fault::Partition { one_way: false, .. }
                | Fault::Tcp {
                    fault: TcpFault::Dial,
                    ..
                }
        ) {
            Target::Link(a, b)
        } else {
            Target::DirectedLink(from, to)
        };
        self.active.push(Active {
            target,
            ends: now + Duration::from_millis(length),
            fault: fault.inject(harness)?,
            label,
        });
        self.launched += 1;
        Ok(true)
    }

    fn crash(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        node: usize,
        now: Duration,
    ) -> Result<()> {
        let length = self.rng.random_range(20..=190);
        let generation = harness.nodes.borrow()[node].generation;
        let power_loss = self.rng.random_ratio(3, 10);
        let reordered = power_loss && self.rng.random_ratio(1, 2);
        let reorder_seed = self.rng.next_u64();
        harness.note(format_args!(
            "chaos crash {} generation={generation} duration={length}ms relay={} power_loss={power_loss} reordered={reordered}",
            NAMES[node],
            self.relays.contains(&node)
        ));
        coverage.arm("chaos:crash");
        if power_loss {
            let _ = harness.disks[node].begin_power_loss();
        }
        let injected = Fault::Crash(node).inject(harness)?;
        if power_loss {
            if reordered {
                if let Ok((_, _, applied)) =
                    harness.disks[node].complete_power_loss_reordered(reorder_seed)
                {
                    if applied > 0 {
                        coverage.hit("chaos:power-loss-reordered-dirty-subset");
                    }
                }
            } else {
                let _ = harness.disks[node].complete_power_loss();
            }
            coverage.hit("chaos:power-loss-wal-crash");
        }
        self.active.push(Active {
            target: Target::Node(node),
            ends: now + Duration::from_millis(length),
            fault: injected,
            label: "crash",
        });
        Ok(())
    }

    fn launch_freeze_node(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        if self.active.iter().any(|a| a.label == "freeze-node") {
            return Ok(false);
        }
        let candidates: Vec<usize> = (0..harness.peers.len())
            .filter(|&node| {
                self.node_can_fault(harness, node)
                    && !self.has_active_node_fault_in(node, &[FaultCategory::Mailbox])
                    && harness.lsp_node != Some(node)
                    && !harness.is_node_frozen(node)
                    && node_has_active_traffic(harness, node)
            })
            .collect();
        let Some(node) = candidates.into_iter().choose(&mut self.rng) else {
            return Ok(false);
        };
        let dur_ms = self.rng.random_range(80..=260);
        let duration = Duration::from_millis(dur_ms);
        harness.note(format_args!(
            "chaos freeze-node {} duration={dur_ms}ms",
            NAMES[node]
        ));
        coverage.arm("chaos:freeze-node");
        let injection = Fault::FreezeNode { node, duration }.inject(harness)?;
        self.active.push(Active {
            target: Target::Node(node),
            ends: now + duration,
            fault: injection,
            label: "freeze-node",
        });
        Ok(true)
    }

    /// Symmetric or asymmetric two-island graph bisection partition: split `0..nodes` into
    /// disjoint islands `S` and `V \ S` and cut all edges crossing the bisection boundary.
    fn launch_bisection_partition(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let n = harness.peers.len();
        if n < 4
            || self
                .active
                .iter()
                .any(|a| matches!(a.label, "bisection-partition" | "eclipse-partition"))
        {
            return Ok(false);
        }
        let Some(rng) = self.eclipse_rng.as_mut() else {
            return Ok(false);
        };
        let mut perm: Vec<usize> = (0..n).collect();
        rng.shuffle(&mut perm);
        let half = n / 2;
        let island_a: BTreeSet<usize> = perm[..half].iter().copied().collect();
        let cut_edges: Vec<(usize, usize)> = harness
            .links
            .keys()
            .copied()
            .filter(|&(u, v)| u < v && (island_a.contains(&u) != island_a.contains(&v)))
            .collect();
        if cut_edges.is_empty() {
            return Ok(false);
        }
        let all_clear = cut_edges.iter().all(|&(a, b)| {
            harness.link(a, b)
                && self.protected_open != Some((a, b))
                && self.protected_node != Some(a)
                && self.protected_node != Some(b)
                && !self
                    .active
                    .iter()
                    .any(|w| w.target.touches_unordered_link(a, b))
        });
        if !all_clear {
            return Ok(false);
        }
        let one_way = rng.random_ratio(1, 2);
        let length = rng.random_range(120..=320);
        let ends = now + Duration::from_millis(length);
        harness.note(format_args!(
            "chaos bisection-partition island_a_len={half} cut_edges={} one_way={one_way} duration={length}ms",
            cut_edges.len()
        ));
        coverage.arm("chaos:bisection-partition");
        if one_way {
            coverage.hit("chaos:bisection-asymmetric");
        } else {
            coverage.hit("chaos:bisection-symmetric");
        }
        for (idx, (u, v)) in cut_edges.into_iter().enumerate() {
            let (from, to) = if island_a.contains(&u) {
                (u, v)
            } else {
                (v, u)
            };
            let injection = Fault::Partition { from, to, one_way }.inject(harness)?;
            let label = if idx == 0 {
                "bisection-partition"
            } else {
                "bisection-partition-link"
            };
            self.active.push(Active {
                target: if one_way {
                    Target::DirectedLink(from, to)
                } else {
                    Target::Link(u, v)
                },
                ends,
                fault: injection,
                label,
            });
        }
        Ok(true)
    }

    fn launch_correlated_multi_crash(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let mut pairs: Vec<(usize, usize)> = harness
            .links
            .keys()
            .copied()
            .filter(|&(a, b)| {
                a < b && self.node_can_fault(harness, a) && self.node_can_fault(harness, b)
            })
            .collect();
        if pairs.is_empty() {
            return Ok(false);
        }
        pairs.sort_unstable();
        let (a, b) = pairs[self.rng.random_range(0..pairs.len())];
        harness.note(format_args!(
            "chaos correlated-multi-crash {}+{}",
            NAMES[a], NAMES[b]
        ));
        self.crash(harness, coverage, a, now)?;
        self.crash(harness, coverage, b, now)?;
        coverage.hit("chaos:correlated-multi-crash");
        Ok(true)
    }

    fn node_can_fault(&self, harness: &Harness, node: usize) -> bool {
        self.node_can_fault_for(harness, node, FaultCategory::Crash)
    }

    /// Domain-scoped node fault eligibility: `Crash` remains exclusive on a node (and no fault
    /// arms on an offline or opening-protected node), while orthogonal fault domains (`Chain`,
    /// `Watchtower`, `Mailbox`, `Storage`, `ProtocolPause`, `Partition`) may overlap on the same
    /// live node (at most 1 active per `(node, category)`).
    fn node_can_fault_for(&self, harness: &Harness, node: usize, category: FaultCategory) -> bool {
        if !harness.node_available(node)
            || self.protected_node == Some(node)
            || self
                .protected_open
                .is_some_and(|(a, b)| node == a || node == b)
        {
            return false;
        }
        if category == FaultCategory::Crash {
            return !self.cuts.iter().any(|cut| cut.node == node)
                && !self.external_reservations.iter().any(|&(n, _)| n == node)
                && !self.active.iter().any(|active| {
                    active.target == Target::Node(node)
                        && (active.label == "crash"
                            || (active_label_category(active.label)
                                == Some(FaultCategory::Storage)
                                && !matches!(
                                    active.fault,
                                    Injection::Sqlite {
                                        fault: DiskFault::Busy,
                                        ..
                                    } if harness.disks[node].fatal_hit().is_none()
                                )))
                });
        }
        if category == FaultCategory::ProtocolPause {
            return !self.cuts.iter().any(|cut| cut.node == node)
                && !self.external_reservations.iter().any(|&(n, _)| n == node)
                && !self.active.iter().any(|active| {
                    active.target == Target::Node(node)
                        && (active.label == "crash"
                            || (active_label_category(active.label)
                                == Some(FaultCategory::Storage)
                                && !matches!(
                                    active.fault,
                                    Injection::Sqlite {
                                        fault: DiskFault::Busy,
                                        ..
                                    } if harness.disks[node].fatal_hit().is_none()
                                )))
                });
        }
        let check_node = if category == FaultCategory::Watchtower {
            Self::resolve_watchtower_node(harness, node)
        } else {
            node
        };
        if self
            .external_reservations
            .iter()
            .any(|&(n, cat)| n == check_node && (cat == FaultCategory::Crash || cat == category))
        {
            return false;
        }
        !self.active.iter().any(|active| {
            active.target == Target::Node(check_node)
                && active_label_category(active.label)
                    .is_some_and(|cat| cat == FaultCategory::Crash || cat == category)
        })
    }

    fn launch_tower_fault(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let active_tower_faults = self
            .active
            .iter()
            .filter(|active| {
                active.label.starts_with("tower-rpc")
                    || active.label == "tower-partition"
                    || active.label == "watchtower-sqlite"
                    || active.label == "watchtower-chain"
            })
            .count();
        let max_tower_faults = if self.profile == FaultProfile::WatchtowerHostile {
            3
        } else {
            2
        };
        if active_tower_faults >= max_tower_faults {
            return Ok(false);
        }
        let Some(towers) = &harness.watchtowers else {
            return Ok(false);
        };
        let has_chain_on = |idx: usize| {
            self.active
                .iter()
                .any(|a| a.target == Target::Node(idx) && a.label == "watchtower-chain")
        };
        let chain_candidates: Vec<usize> = towers
            .iter()
            .enumerate()
            .filter_map(|(idx, tower)| {
                let server_idx = tower.server_index();
                (!has_chain_on(idx)
                    && !has_chain_on(server_idx)
                    && !self.has_external_watchtower_reservation(harness, idx)
                    && *tower.enabled.borrow()
                    && tower.actor.borrow().is_some())
                .then_some(idx)
            })
            .collect();
        // In `BuiltIn` tower mode (`watchtower_disks.is_empty()`), or on 1/3 of `External`
        // watchtower draws, inject a real `WatchtowerChain` fault (Slow/Timeout/IndexerLag/Offline)
        // so `FaultCategory::Watchtower` stays active on 100% of topologies.
        let use_wt_chain = !chain_candidates.is_empty()
            && (harness.watchtower_disks.is_empty() || self.rng.random_ratio(1, 3));
        if use_wt_chain {
            let idx = chain_candidates
                .into_iter()
                .choose(&mut self.rng)
                .expect("non-empty watchtower chain candidates");
            let length = self.rng.random_range(40..=110);
            let fault = match self.rng.random_range(0..4) {
                0 => ChainFault::Slow(Duration::from_millis(self.rng.random_range(15..=40))),
                1 => ChainFault::Timeout(Duration::from_millis(self.rng.random_range(15..=30))),
                2 => ChainFault::IndexerLag(self.rng.random_range(1..=6)),
                _ => ChainFault::Offline,
            };
            harness.note(format_args!(
                "chaos watchtower-chain {} {fault:?} duration={length}ms",
                NAMES[idx]
            ));
            coverage.arm("chaos:watchtower-chain");
            let injection = Fault::WatchtowerChain {
                node: idx,
                request: None,
                fault,
            }
            .inject(harness)?;
            self.active.push(Active {
                target: Target::Node(Self::resolve_watchtower_node(harness, idx)),
                ends: now + Duration::from_millis(length),
                fault: injection,
                label: "watchtower-chain",
            });
            return Ok(true);
        }
        if harness.watchtower_disks.is_empty() {
            return Ok(false);
        }
        let shared_external = harness.watchtower_disks.len() == 1
            && towers.len() > 1
            && towers[0].mode == TowerMode::External;
        let any_inflight = (0..harness.peers.len()).any(|n| node_has_active_traffic(harness, n));
        let has_sqlite_on = |srv: usize| {
            self.active
                .iter()
                .any(|a| a.target == Target::Node(srv) && a.label == "watchtower-sqlite")
        };
        let has_rpc_on = |node: usize| {
            self.active.iter().any(|a| {
                a.target == Target::Node(node)
                    && (a.label.starts_with("tower-rpc") || a.label == "tower-partition")
            })
        };
        let server_candidates: Vec<usize> = if shared_external {
            if !has_sqlite_on(0)
                && !has_chain_on(0)
                && !self.has_external_watchtower_reservation(harness, 0)
                && *towers[0].enabled.borrow()
                && towers[0].actor.borrow().is_some()
                && any_inflight
            {
                vec![0]
            } else {
                vec![]
            }
        } else {
            towers
                .iter()
                .enumerate()
                .filter_map(|(node, tower)| {
                    (tower.mode == TowerMode::External
                        && node < harness.watchtower_disks.len()
                        && !has_sqlite_on(node)
                        && !has_chain_on(node)
                        && !self.has_external_watchtower_reservation(harness, node)
                        && *tower.enabled.borrow()
                        && tower.actor.borrow().is_some()
                        && (node_has_active_traffic(harness, node)
                            || !harness.node_available(node)))
                    .then_some(node)
                })
                .collect()
        };
        let rpc_candidates: Vec<usize> = towers
            .iter()
            .enumerate()
            .filter_map(|(node, tower)| {
                let server = if shared_external { 0 } else { node };
                (tower.mode == TowerMode::External
                    && !has_rpc_on(node)
                    && !self.has_external_watchtower_reservation(harness, node)
                    && self.protected_node != Some(node)
                    && harness.node_available(node)
                    && *tower.enabled.borrow()
                    && towers
                        .get(server)
                        .is_some_and(|srv| srv.actor.borrow().is_some())
                    && node_has_active_traffic(harness, node))
                .then_some(node)
            })
            .collect();
        let Some(rng) = &mut self.storage_chaos_rng else {
            return Ok(false);
        };
        let sqlite_num = if self.profile == FaultProfile::WatchtowerHostile {
            1u32
        } else {
            2u32
        };
        if rng.random_ratio(sqlite_num, 4) && !server_candidates.is_empty() {
            let server = server_candidates
                .into_iter()
                .choose(rng)
                .expect("non-empty servers");
            let length = rng.random_range(120..=260);
            let wt_fault = match rng.random_range(0..7) {
                0 => DiskFault::Busy,
                1 => DiskFault::Locked,
                2 => DiskFault::WriteIo,
                3 => DiskFault::TornWrite,
                4 => DiskFault::DiskFull,
                5 => DiskFault::ReadIo,
                _ => DiskFault::SyncIo,
            };
            let wt_batch = if matches!(
                wt_fault,
                DiskFault::Busy | DiskFault::Locked | DiskFault::ReadIo
            ) || rng.random_ratio(1, 2)
            {
                None
            } else {
                let prefix = match rng.random_range(0..3) {
                    0 => fnn::fiber_types::schema::WATCHTOWER_CHANNEL_PREFIX,
                    1 => fnn::fiber_types::schema::WATCHTOWER_PREIMAGE_PREFIX,
                    _ => fnn::fiber_types::schema::WATCHTOWER_NUMBERED_SETTLEMENT_PREFIX,
                };
                Some(BatchTarget {
                    put_prefix: Some(vec![prefix]),
                    delete_prefix: None,
                })
            };
            harness.note(format_args!(
                "chaos watchtower-sqlite {} {wt_fault:?} batch={} duration={length}ms",
                NAMES[server],
                wt_batch.is_some()
            ));
            coverage.arm("chaos:watchtower-sqlite");
            let injection = Fault::WatchtowerSqlite {
                node: server,
                fault: wt_fault,
                batch: wt_batch,
            }
            .inject(harness)?;
            self.active.push(Active {
                target: Target::Node(server),
                ends: now + Duration::from_millis(length),
                fault: injection,
                label: "watchtower-sqlite",
            });
            return Ok(true);
        }
        let Some(node) = rpc_candidates.into_iter().choose(rng) else {
            return Ok(false);
        };
        // ~20% of external watchtower draws inject a sustained TCP partition (bidirectional or
        // one-way) between the node and its external watchtower server.
        if rng.random_ratio(1, 5) {
            let one_way = rng.random_ratio(1, 2);
            let length = rng.random_range(150..=400);
            harness.note(format_args!(
                "chaos tower-partition {} one_way={one_way} duration={length}ms",
                NAMES[node]
            ));
            coverage.arm("chaos:tower-partition");
            let injection = Fault::TowerPartition { node, one_way }.inject(harness)?;
            self.active.push(Active {
                target: Target::Node(node),
                ends: now + Duration::from_millis(length),
                fault: injection,
                label: "tower-partition",
            });
            return Ok(true);
        }
        let tower_fault = if self.profile == FaultProfile::WatchtowerHostile {
            match rng.random_range(0..12) {
                0..=1 => TowerRpcFault::DropRequest {
                    method: None,
                    once: true,
                },
                2 => TowerRpcFault::DropRequest {
                    method: Some("create_preimage"),
                    once: true,
                },
                3..=5 => TowerRpcFault::AuthRejectionProbe {
                    method: None,
                    once: true,
                },
                6 => TowerRpcFault::DelayRequest {
                    method: None,
                    duration: Duration::from_millis(rng.random_range(15..=45)),
                    once: true,
                },
                7 => TowerRpcFault::DuplicateRequest {
                    method: None,
                    copies: 2,
                    once: true,
                },
                8 => TowerRpcFault::ConcurrentDuplicateRequest {
                    method: None,
                    copies: 2,
                    once: true,
                },
                9 => TowerRpcFault::DropResponseAfterCommit {
                    method: None,
                    once: true,
                },
                _ => TowerRpcFault::PartialFrameEof {
                    method: None,
                    once: true,
                },
            }
        } else {
            match rng.random_range(0..8) {
                0 => TowerRpcFault::DelayRequest {
                    method: None,
                    duration: Duration::from_millis(rng.random_range(15..=45)),
                    once: true,
                },
                1 => TowerRpcFault::DuplicateRequest {
                    method: None,
                    copies: 2,
                    once: true,
                },
                2 => TowerRpcFault::ConcurrentDuplicateRequest {
                    method: None,
                    copies: 2,
                    once: true,
                },
                3 => TowerRpcFault::DropResponseAfterCommit {
                    method: None,
                    once: true,
                },
                4 => TowerRpcFault::PartialFrameEof {
                    method: None,
                    once: true,
                },
                5 => TowerRpcFault::DropRequest {
                    method: None,
                    once: true,
                },
                6 => TowerRpcFault::DropRequest {
                    method: Some("create_preimage"),
                    once: true,
                },
                _ => TowerRpcFault::AuthRejectionProbe {
                    method: None,
                    once: true,
                },
            }
        };
        let label = match tower_fault {
            TowerRpcFault::DropRequest { .. } => "tower-rpc-drop-request",
            TowerRpcFault::AuthRejectionProbe { .. } => "tower-rpc-auth-rejection",
            _ => "tower-rpc",
        };
        let length = rng.random_range(140..=280);
        harness.note(format_args!(
            "chaos tower-rpc {} {tower_fault:?} duration={length}ms",
            NAMES[node]
        ));
        coverage.arm("chaos:tower-rpc");
        let injection = Fault::TowerRpc {
            node,
            fault: tower_fault,
        }
        .inject(harness)?;
        self.active.push(Active {
            target: Target::Node(node),
            ends: now + Duration::from_millis(length),
            fault: injection,
            label,
        });
        Ok(true)
    }

    fn launch_storage_fault(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let candidates: Vec<_> = (0..harness.peers.len())
            .filter(|&node| {
                self.node_can_fault_for(harness, node, FaultCategory::Storage)
                    && node_has_active_traffic(harness, node)
            })
            .collect();
        let Some(rng) = &mut self.storage_chaos_rng else {
            return Ok(false);
        };
        let Some(node) = candidates.into_iter().choose(rng) else {
            return Ok(false);
        };
        const FAULTS: [DiskFault; 7] = [
            DiskFault::WriteIo,
            DiskFault::TornWrite,
            DiskFault::DiskFull,
            DiskFault::SyncIo,
            DiskFault::ReadIo,
            DiskFault::Locked,
            DiskFault::Busy,
        ];
        let need_read_io = self.payment_wave.as_ref().is_some_and(|w| !w.read_io_fired);
        let can_bitrot_probe = !need_read_io
            && self
                .payment_wave
                .as_ref()
                .is_some_and(|w| w.silent_bitrot_probes < 2);
        if can_bitrot_probe && rng.random_ratio(1, 6) {
            let bitrot_seed = rng.next_u64();
            if let Some(wave) = self.payment_wave.as_mut() {
                wave.silent_bitrot_probes += 1;
            }
            if run_bounded_silent_bitrot_probe(harness, coverage, node, bitrot_seed)? {
                self.fired_categories.insert(FaultCategory::Storage);
                return Ok(true);
            }
        }
        if !need_read_io && rng.random_ratio(1, 5) {
            let torn_seed = rng.next_u64();
            let length = rng.random_range(120..=260);
            harness.note(format_args!(
                "chaos wal_torn_write {} seed={torn_seed:#x} duration={length}ms",
                NAMES[node]
            ));
            coverage.arm("chaos:wal_torn_write");
            let injection = Fault::WalTornWrite {
                node,
                seed: torn_seed,
            }
            .inject(harness)?;
            self.active.push(Active {
                target: Target::Node(node),
                ends: now + Duration::from_millis(length),
                fault: injection,
                label: "wal_torn_write",
            });
            return Ok(true);
        }
        let disk_fault = if need_read_io
            || (self.profile == FaultProfile::RelayCrashStorm && rng.random_ratio(1, 2))
        {
            DiskFault::ReadIo
        } else {
            FAULTS[rng.random_range(0..FAULTS.len())]
        };
        if matches!(disk_fault, DiskFault::ReadIo) {
            if let Some(wave) = self.payment_wave.as_mut() {
                wave.read_io_fired = true;
            }
        }
        let length = rng.random_range(120..=260);
        harness.note(format_args!(
            "chaos sqlite {} {disk_fault:?} duration={length}ms",
            NAMES[node]
        ));
        coverage.arm("chaos:sqlite");
        let injection = Fault::Sqlite {
            node,
            fault: disk_fault,
            batch: None,
        }
        .inject(harness)?;
        self.active.push(Active {
            target: Target::Node(node),
            ends: now + Duration::from_millis(length),
            fault: injection,
            label: "sqlite",
        });
        Ok(true)
    }

    fn launch_chain_fault(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        if self
            .active
            .iter()
            .filter(|active| active.label == "chain-fault")
            .count()
            >= 2
        {
            return Ok(false);
        }
        let candidates: Vec<_> = (0..harness.peers.len())
            .filter(|&node| self.node_can_fault_for(harness, node, FaultCategory::Chain))
            .collect();
        let Some(node) = candidates.into_iter().choose(&mut self.rng) else {
            return Ok(false);
        };
        let fault = match self.rng.random_range(0..4) {
            0 => ChainFault::Slow(Duration::from_millis(self.rng.random_range(15..=40))),
            1 => ChainFault::Timeout(Duration::from_millis(self.rng.random_range(15..=35))),
            2 => ChainFault::IndexerLag(self.rng.random_range(1..=6)),
            _ => ChainFault::Offline,
        };
        let length = self.rng.random_range(40..=110);
        harness.note(format_args!(
            "chaos chain-fault {} {fault:?} duration={length}ms",
            NAMES[node]
        ));
        coverage.arm("chaos:chain-fault");
        let injection = Fault::Chain {
            node,
            request: None,
            fault,
        }
        .inject(harness)?;
        if let Some(live) = harness.nodes.borrow()[node].node.as_ref() {
            let _ = crate::host::send(
                &live.actor,
                fnn::fiber::NetworkActorMessage::new_command(
                    FiberActorCommand::CheckChannelsShutdown,
                ),
            );
        }
        self.active.push(Active {
            target: Target::Node(node),
            ends: now + Duration::from_millis(length),
            fault: injection,
            label: "chain-fault",
        });
        Ok(true)
    }

    fn launch_eclipse_partition(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        if self
            .active
            .iter()
            .any(|active| active.label == "eclipse-partition")
        {
            return Ok(false);
        }
        let collect_candidates = |nodes: Vec<usize>| -> Vec<(usize, Vec<(usize, usize)>)> {
            nodes
                .into_iter()
                .filter_map(|hub| {
                    if !self.node_can_fault_for(harness, hub, FaultCategory::Partition) {
                        return None;
                    }
                    let incident: Vec<(usize, usize)> = harness
                        .links
                        .keys()
                        .copied()
                        .filter(|&(a, b)| a < b && (a == hub || b == hub))
                        .collect();
                    if incident.len() < 2 {
                        return None;
                    }
                    let all_eligible = incident.iter().all(|&(a, b)| {
                        harness.link(a, b)
                            && self.protected_open != Some((a, b))
                            && self.protected_node != Some(a)
                            && self.protected_node != Some(b)
                            && !self
                                .active
                                .iter()
                                .any(|window| window.target.touches_unordered_link(a, b))
                    });
                    all_eligible.then_some((hub, incident))
                })
                .collect()
        };
        let relay_nodes: Vec<usize> = self.relays.iter().copied().collect();
        let mut candidates = collect_candidates(relay_nodes);
        if candidates.is_empty() {
            candidates = collect_candidates((0..harness.peers.len()).collect());
        }
        let Some(rng) = self.eclipse_rng.as_mut() else {
            return Ok(false);
        };
        let Some((hub, incident)) = candidates.into_iter().choose(rng) else {
            return Ok(false);
        };
        let one_way = rng.random_ratio(1, 2);
        let length = rng.random_range(120..=360);
        let ends = now + Duration::from_millis(length);
        harness.note(format_args!(
            "chaos eclipse-partition {} links={} one_way={one_way} duration={length}ms",
            NAMES[hub],
            incident.len()
        ));
        coverage.arm("chaos:eclipse-partition");
        let inbound_eclipse = one_way && rng.random_ratio(1, 2);
        for (idx, (a, b)) in incident.into_iter().enumerate() {
            let peer = if a == hub { b } else { a };
            let (from, to) = if inbound_eclipse {
                (peer, hub)
            } else {
                (hub, peer)
            };
            let injection = Fault::Partition { from, to, one_way }.inject(harness)?;
            let label = if idx == 0 {
                "eclipse-partition"
            } else {
                "eclipse-partition-link"
            };
            self.active.push(Active {
                target: if one_way {
                    Target::DirectedLink(from, to)
                } else {
                    Target::Link(a, b)
                },
                ends,
                fault: injection,
                label,
            });
        }
        Ok(true)
    }

    /// Partial non-transitive partition: partition a single edge `(u, v)` (bidirectional or
    /// Pick a direct link `(a, b)` that remains reachable via an alternative 2- or 3-hop live
    /// bridge path (avoiding `(a, b)` and active link faults) and inject a non-transitive
    /// partition on `(a, b)` so gossip/routing/onion traffic must route around the split.
    fn launch_nontransitive_partition(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let num_nodes = harness.peers.len();
        let edge_healthy = |u: usize, v: usize, blocked: (usize, usize)| -> bool {
            let pair = (u.min(v), u.max(v));
            pair != blocked
                && harness.links.contains_key(&(u, v))
                && harness.link(u, v)
                && !self.active.iter().any(|win| {
                    win.target.touches_unordered_link(pair.0, pair.1)
                        && matches!(
                            win.label,
                            "partition"
                                | "eclipse-partition"
                                | "nontransitive-partition"
                                | "disconnect"
                        )
                })
        };
        let mut candidates: Vec<(usize, usize, usize)> = Vec::new();
        for &(a, b) in harness.links.keys() {
            if a >= b
                || !harness.link(a, b)
                || self.protected_open == Some((a, b))
                || self.protected_node == Some(a)
                || self.protected_node == Some(b)
                || !self.node_can_fault_for(harness, a, FaultCategory::Partition)
                || !self.node_can_fault_for(harness, b, FaultCategory::Partition)
                || self
                    .active
                    .iter()
                    .any(|w| w.target.touches_unordered_link(a, b))
            {
                continue;
            }
            // BFS up to 3 hops avoiding direct edge (a, b) so non-triangle 6-node meshes also qualify.
            let mut visited = vec![false; num_nodes];
            visited[a] = true;
            let mut queue = std::collections::VecDeque::new();
            let mut bridge_first_hop = None;
            for (w, seen) in visited.iter_mut().enumerate() {
                if w != a && w != b && harness.node_available(w) && edge_healthy(a, w, (a, b)) {
                    *seen = true;
                    queue.push_back((w, w, 1usize));
                }
            }
            while let Some((cur, first_hop, depth)) = queue.pop_front() {
                if edge_healthy(cur, b, (a, b)) {
                    bridge_first_hop = Some(first_hop);
                    break;
                }
                if depth >= 3 {
                    continue;
                }
                for (next, seen) in visited.iter_mut().enumerate() {
                    if !*seen
                        && next != b
                        && harness.node_available(next)
                        && edge_healthy(cur, next, (a, b))
                    {
                        *seen = true;
                        queue.push_back((next, first_hop, depth + 1));
                    }
                }
            }
            if let Some(w) = bridge_first_hop {
                candidates.push((a, b, w));
            }
        }
        let Some(rng) = self.eclipse_rng.as_mut() else {
            return Ok(false);
        };
        let Some((a, b, bridge)) = candidates.into_iter().choose(rng) else {
            return Ok(false);
        };
        let one_way = rng.random_ratio(1, 2);
        let (from, to) = if rng.random() { (a, b) } else { (b, a) };
        let length = rng.random_range(250..=500);
        harness.note(format_args!(
            "chaos nontransitive-partition {}->{} bridge={} one_way={one_way} duration={length}ms",
            NAMES[from], NAMES[to], NAMES[bridge]
        ));
        coverage.arm("chaos:nontransitive-partition");
        if let Some(wave) = self.payment_wave.as_mut() {
            wave.nontransitive_fired = true;
        }
        let injection = Fault::Partition { from, to, one_way }.inject(harness)?;
        self.active.push(Active {
            target: if one_way {
                Target::DirectedLink(from, to)
            } else {
                Target::Link(a, b)
            },
            ends: now + Duration::from_millis(length),
            fault: injection,
            label: "nontransitive-partition",
        });
        Ok(true)
    }

    /// Strict one-way link-level asymmetric partition: drop all outbound Fiber & gossip frames
    /// in direction `from -> to` while leaving `to -> from` completely open and deliverable.
    fn launch_asymmetric_partition(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let directed_links: Vec<(usize, usize)> = harness
            .links
            .keys()
            .copied()
            .filter(|&(from, to)| {
                let (a, b) = (from.min(to), from.max(to));
                harness.link(a, b)
                    && harness.node_available(a)
                    && harness.node_available(b)
                    && self.protected_open != Some((a, b))
                    && self.protected_node != Some(a)
                    && self.protected_node != Some(b)
                    && !self
                        .active
                        .iter()
                        .any(|w| w.target.conflicts_directed(from, to))
            })
            .collect();
        let active_links: Vec<(usize, usize)> = directed_links
            .iter()
            .copied()
            .filter(|&(from, to)| link_has_active_traffic(harness, from.min(to), from.max(to)))
            .collect();
        let pool = if !active_links.is_empty() {
            active_links
        } else {
            directed_links
        };
        let Some(rng) = self.eclipse_rng.as_mut() else {
            return Ok(false);
        };
        let Some((from, to)) = pool.into_iter().choose(rng) else {
            return Ok(false);
        };
        let length = rng.random_range(80..=220);
        harness.note(format_args!(
            "chaos asymmetric_partition {}->{} (reverse {}->{} open) duration={length}ms",
            NAMES[from], NAMES[to], NAMES[to], NAMES[from]
        ));
        coverage.arm("chaos:asymmetric_partition");
        let injection = Fault::AsymmetricPartition { from, to }.inject(harness)?;
        self.active.push(Active {
            target: Target::DirectedLink(from, to),
            ends: now + Duration::from_millis(length),
            fault: injection,
            label: "asymmetric_partition",
        });
        Ok(true)
    }

    fn launch_adversarial(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let links = harness
            .links
            .keys()
            .copied()
            .filter(|&(a, b)| {
                a < b
                    && harness.link(a, b)
                    && harness.nodes.borrow()[a].node.is_some()
                    && harness.nodes.borrow()[b].node.is_some()
                    && (find_online_channel(harness, a, b).is_some()
                        || link_has_active_traffic(harness, a, b))
                    && self.protected_open != Some((a, b))
                    && self.protected_node != Some(a)
                    && self.protected_node != Some(b)
                    && !self
                        .active
                        .iter()
                        .any(|window| window.target.touches_unordered_link(a, b))
            })
            .collect::<Vec<_>>();
        let active_links: Vec<_> = links
            .iter()
            .copied()
            .filter(|&(a, b)| link_has_active_traffic(harness, a, b))
            .collect();
        let Some(rng) = self.adversarial_rng.as_mut() else {
            return Ok(false);
        };
        let pool = if !active_links.is_empty() {
            active_links
        } else {
            links
        };
        let Some((a, b)) = pool.into_iter().choose(rng) else {
            return Ok(false);
        };
        let (from, to) = if rng.random() { (a, b) } else { (b, a) };
        let any_endpoint_down = !harness.node_available(a) || !harness.node_available(b);
        let bidirectional_busy =
            !any_endpoint_down && link_has_bidirectional_tlc_traffic(harness, a, b);
        let online_channel = find_online_channel(harness, from, to);
        let reconnect_matcher = if online_channel.is_some() {
            FrameMatcher::kind(FrameKindFilter::ReestablishChannelV2)
        } else {
            FrameMatcher::any()
        };
        let choice = rng.random_range(0..5);

        let mut reset_after_arm = false;
        let (fault, label, length): (Fault, &'static str, u64) = match choice {
            4 if harness
                .links
                .get(&(from, to))
                .is_some_and(|ctrl| ctrl.recorded_frame_count() > 0) =>
            {
                let replay_seed = rng.next_u64();
                (
                    Fault::FrameReplay {
                        from,
                        to,
                        seed: replay_seed,
                    },
                    "frame_replay",
                    40,
                )
            }
            0 => {
                let delay_ms = rng.random_range(25..=250);
                let out_of_order = rng.random_ratio(1, 2);
                let persistent = rng.random_ratio(7, 20);
                let matcher = if bidirectional_busy {
                    FrameMatcher::any()
                } else {
                    reset_after_arm = true;
                    reconnect_matcher
                };
                (
                    Fault::AdversarialDelayPeerFrame {
                        from,
                        to,
                        rule: AdversarialDelayRule {
                            matcher,
                            duration: Duration::from_millis(delay_ms),
                            out_of_order,
                            persistent,
                        },
                    },
                    "adv-delay-ooo",
                    delay_ms + 240,
                )
            }
            1 => {
                let copies = rng.random_range(2..=3);
                let max_triggers = Some(rng.random_range(1..=3));
                let matcher = if bidirectional_busy {
                    FrameMatcher::any()
                } else {
                    reset_after_arm = true;
                    reconnect_matcher
                };
                (
                    Fault::DuplicatePeerFrame {
                        from,
                        to,
                        matcher,
                        copies,
                        max_triggers,
                    },
                    "duplicate-frame",
                    rng.random_range(240..=360),
                )
            }
            2 => {
                let (matcher, length) = if bidirectional_busy {
                    (
                        FrameMatcher::any(),
                        if rng.random_ratio(1, 4) {
                            rng.random_range(220..=450)
                        } else {
                            rng.random_range(100..=240)
                        },
                    )
                } else {
                    reset_after_arm = true;
                    (reconnect_matcher, rng.random_range(140..=300))
                };
                (
                    Fault::BlackholePeer { from, to, matcher },
                    "blackhole",
                    length,
                )
            }
            _ => {
                if let Some((channel_id, nonce_json)) = online_channel {
                    let actions = build_protocol_fuzz_burst(rng, channel_id, &nonce_json)?;
                    (
                        Fault::FloodWire {
                            from,
                            to,
                            actions,
                            allow_malformed_disconnect: false,
                        },
                        "protocol-fuzz",
                        40,
                    )
                } else {
                    reset_after_arm = true;
                    let copies = rng.random_range(2..=3);
                    (
                        Fault::DuplicatePeerFrame {
                            from,
                            to,
                            matcher: reconnect_matcher,
                            copies,
                            max_triggers: Some(rng.random_range(1..=3)),
                        },
                        "duplicate-frame",
                        rng.random_range(140..=260),
                    )
                }
            }
        };

        harness.note(format_args!(
            "chaos {label} {}->{} duration={length}ms",
            NAMES[from], NAMES[to]
        ));
        coverage.arm(format!("chaos:{label}"));
        let injection = fault.inject(harness)?;
        if reset_after_arm {
            harness.reset_link(from, to);
        }
        self.active.push(Active {
            target: Target::Link(a, b),
            ends: now + Duration::from_millis(length),
            fault: injection,
            label,
        });
        Ok(true)
    }
}

fn run_bounded_silent_bitrot_probe(
    harness: &Harness,
    coverage: &crate::oracle::CoverageTracker,
    node: usize,
    seed: u64,
) -> Result<bool> {
    let Ok(snapshot) = harness.disks[node].snapshot_disk() else {
        return Ok(false);
    };
    if snapshot.file_count() == 0 {
        return Ok(false);
    }
    let Ok(temp) = tempfile::tempdir() else {
        return Ok(false);
    };
    let Ok(rebased) = snapshot.rebased_to(temp.path()) else {
        return Ok(false);
    };
    let outcome = crate::sqlite_vfs::allow_faults_for_standalone_disk(|| {
        let Ok(scratch_disk) = crate::sqlite_vfs::SimulatedDisk::new_in_memory(temp.path()) else {
            return Ok(None);
        };
        if scratch_disk.restore_disk_snapshot(&rebased).is_err() {
            return Ok(None);
        }
        let db_path = temp.path().join("data.sqlite");
        if !crate::sqlite_vfs::db_exists(&db_path) {
            return Ok(None);
        }
        // Skip snapshots whose DB cannot even open cleanly before bitrot is armed
        // (e.g., mid-initialization or zero-byte scratch file).
        let Ok(precheck) = crate::sqlite_vfs::open_readonly_connection(&db_path) else {
            return Ok(None);
        };
        if precheck
            .query_row("PRAGMA page_count", [], |r| r.get::<_, i64>(0))
            .is_err_and(|_| true)
        {
            return Ok(None);
        }
        drop(precheck);

        scratch_disk.arm_silent_page_bitrot(seed);
        match scratch_disk.verify_silent_bitrot_fail_closed(&db_path) {
            Ok(outcome) => Ok(Some(outcome)),
            Err(err) if err.contains("did not fire") => Ok(None),
            Err(err) => Err(anyhow::anyhow!(
                "silent_page_bitrot probe on {}: {err}",
                NAMES[node]
            )),
        }
    })?;
    let Some(outcome) = outcome else {
        return Ok(false);
    };
    harness.note(format_args!(
        "chaos silent_page_bitrot {} seed={seed:#x} outcome={outcome:?}",
        NAMES[node]
    ));
    coverage.arm("chaos:silent_page_bitrot");
    coverage.record_fired("chaos:silent_page_bitrot", 1);
    coverage.hit("silent_page_bitrot");
    Ok(true)
}

fn channel_is_public(harness: &Harness, a: usize, b: usize, channel: Hash256) -> bool {
    harness
        .channel(a, &channel)
        .or_else(|| harness.channel(b, &channel))
        .is_some_and(|st| st.is_public())
}

fn find_negotiating_temp_channel(
    harness: &Harness,
    opener: usize,
    acceptor: usize,
    new_channel_id: Hash256,
) -> Option<Hash256> {
    let store = harness.store(opener).ok()?;
    let peer_key = harness.peers[acceptor];
    let mut ids = store.get_channel_ids_by_pubkey(&peer_key);
    ids.sort();
    ids.into_iter().find(|&id| {
        id != new_channel_id
            && harness
                .channel(opener, &id)
                .is_some_and(|st| matches!(st.state, ChannelState::NegotiatingFunding(_)))
    })
}

/// Per-tick snapshot of live, online `ChannelReady` channels across available nodes so
/// `arm_payment_cut` and `arm_payment_batches` avoid scanning SQLite repeatedly in one tick.
struct LiveMeshSnapshot {
    nodes: Vec<Option<(Store, Vec<std::rc::Rc<ChannelActorState>>)>>,
}

impl LiveMeshSnapshot {
    fn capture(harness: &Harness) -> Self {
        let mut nodes = Vec::with_capacity(harness.peers.len());
        for node in 0..harness.peers.len() {
            let entry = harness.store(node).ok().map(|store| {
                let live: Vec<std::rc::Rc<ChannelActorState>> = harness
                    .channel_ready_ids(node)
                    .into_iter()
                    .filter_map(|channel| harness.channel(node, &channel))
                    .filter(|state| state.connectivity_state == ChannelConnectivityState::Online)
                    .collect();
                (store, live)
            });
            nodes.push(entry);
        }
        Self { nodes }
    }

    fn find_live_channel<T>(
        &self,
        nodes: impl Iterator<Item = usize>,
        mut find: impl FnMut(&Store, &ChannelActorState) -> Option<T>,
    ) -> Option<(usize, T)> {
        for node in nodes {
            let Some(Some((store, channels))) = self.nodes.get(node) else {
                continue;
            };
            for state in channels {
                if let Some(target) = find(store, state) {
                    return Some((node, target));
                }
            }
        }
        None
    }
}

#[allow(dead_code)]
fn find_live_channel<T>(
    harness: &Harness,
    nodes: impl Iterator<Item = usize>,
    mut find: impl FnMut(&Store, &ChannelActorState) -> Option<T>,
) -> Option<(usize, T)> {
    for node in nodes {
        let Ok(store) = harness.store(node) else {
            continue;
        };
        let mut channels = store.get_channel_states(None);
        channels.sort_unstable_by_key(|(_, channel, _)| *channel);
        for (_, channel, state) in channels {
            if state != ChannelState::ChannelReady {
                continue;
            }
            if let Some(state) = harness.channel(node, &channel) {
                if state.connectivity_state == ChannelConnectivityState::Online {
                    if let Some(target) = find(&store, &state) {
                        return Some((node, target));
                    }
                }
            }
        }
    }
    None
}

fn payment_cut_target(
    store: &Store,
    state: &ChannelActorState,
    point: ProtocolPoint,
) -> Option<Hash256> {
    if matches!(point, ProtocolPoint::InvoiceMarkedReceived) {
        // SettleTlcSet keys this boundary by invoice, on the final hop with a preimage.
        return state.tlc_state.received_tlcs.tlcs.iter().find_map(|tlc| {
            (tlc.removed_reason.is_none()
                && tlc.forwarding_tlc.is_none()
                && store.get_invoice_status(&tlc.payment_hash) == Some(CkbInvoiceStatus::Open)
                && store.get_preimage(&tlc.payment_hash).is_some())
            .then_some(tlc.payment_hash)
        });
    }
    payment_cut_target_for_channel(state, point).then_some(state.id)
}

fn payment_cut_target_for_channel(state: &ChannelActorState, point: ProtocolPoint) -> bool {
    let failed = |tlc: &fnn::fiber_types::TlcInfo| {
        matches!(tlc.removed_reason, Some(RemoveTlcReason::RemoveTlcFail(_)))
    };
    match point {
        ProtocolPoint::PeerFailRecordedBeforeAck => state
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .any(|tlc| failed(tlc) && tlc.removed_confirmed_at.is_none()),
        ProtocolPoint::ForwardRemoveFail => {
            state
                .tlc_state
                .offered_tlcs
                .tlcs
                .iter()
                .any(|tlc| tlc.forwarding_tlc.is_some() && failed(tlc))
                || state
                    .session
                    .remove_effects
                    .iter()
                    .any(|(tlc, _)| tlc.forwarding_tlc.is_some() && failed(tlc))
        }
        ProtocolPoint::ForwardFulfill => state
            .tlc_state
            .offered_tlcs
            .tlcs
            .iter()
            .chain(state.session.remove_effects.iter().map(|(tlc, _)| tlc))
            .any(|tlc| {
                tlc.forwarding_tlc.is_some()
                    && !matches!(
                        tlc.removed_reason,
                        Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_))
                    )
            }),
        ProtocolPoint::CommitmentAck
        | ProtocolPoint::CommitmentSignedPersisted
        | ProtocolPoint::RemoveConfirmedBeforeRelay => state.any_tlc_pending(),
        ProtocolPoint::InboundCommittedBeforeApplyAdd => {
            state.any_tlc_pending() || state.tlc_state.waiting_ack
        }
        ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
        | ProtocolPoint::AttemptPreimagePersistedBeforeSession
        | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck => {
            state.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                tlc.attempt_id.is_some()
                    && tlc.forwarding_tlc.is_none()
                    && tlc.removed_reason.is_none()
            })
        }
        _ => false,
    }
}

fn batch_target(
    kind: BatchWrite,
    store: &Store,
    state: &ChannelActorState,
) -> Option<(&'static str, BatchTarget)> {
    let (label, put_prefix, delete_prefix) = match kind {
        BatchWrite::Channel if state.any_tlc_pending() || state.tlc_state.waiting_ack => {
            ("sqlite-batch", Some(mutable_key(state.id)), None)
        }
        BatchWrite::InvoiceStatus => {
            let has_open = state.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
                tlc.removed_reason.is_none()
                    && store.get_invoice_status(&tlc.payment_hash) == Some(CkbInvoiceStatus::Open)
            });
            if !has_open {
                return None;
            }
            (
                "sqlite-batch-invoice-status",
                Some(vec![CKB_INVOICE_STATUS_PREFIX]),
                None,
            )
        }
        BatchWrite::HoldTlc => {
            // Only target genuine manual hold invoices (`store.get_preimage == None`) so we do
            // not waste arms waiting for `HOLD_TLC_PREFIX` writes on non-hold invoices.
            let hash = state.tlc_state.received_tlcs.tlcs.iter().find_map(|tlc| {
                (tlc.removed_reason.is_none()
                    && store.get_preimage(&tlc.payment_hash).is_none()
                    && matches!(
                        store.get_invoice_status(&tlc.payment_hash),
                        Some(CkbInvoiceStatus::Open | CkbInvoiceStatus::Received)
                    ))
                .then_some(tlc.payment_hash)
            })?;
            if store.get_payment_hold_tlcs(hash).is_empty() {
                ("sqlite-batch-hold-tlc", Some(vec![HOLD_TLC_PREFIX]), None)
            } else {
                ("sqlite-batch-hold-tlc", None, Some(vec![HOLD_TLC_PREFIX]))
            }
        }
        BatchWrite::Preimage
            if state.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                tlc.removed_reason.is_none() && store.get_preimage(&tlc.payment_hash).is_none()
            }) =>
        {
            ("sqlite-batch-preimage", Some(vec![PREIMAGE_PREFIX]), None)
        }
        BatchWrite::PaymentSession if has_payer_attempt_work(state) => (
            "sqlite-batch-payment-session",
            Some(vec![PAYMENT_SESSION_PREFIX]),
            None,
        ),
        BatchWrite::AttemptIndex if has_payer_attempt_work(state) => (
            "sqlite-batch-attempt-index",
            None,
            Some(vec![fnn::fiber_types::schema::ATTEMPT_CHANNEL_INDEX_PREFIX]),
        ),
        _ => return None,
    };
    Some((
        label,
        BatchTarget {
            put_prefix,
            delete_prefix,
        },
    ))
}

fn has_payer_attempt_work(state: &ChannelActorState) -> bool {
    state
        .tlc_state
        .offered_tlcs
        .tlcs
        .iter()
        .chain(state.session.remove_effects.iter().map(|(tlc, _)| tlc))
        .any(|tlc| tlc.attempt_id.is_some() && tlc.forwarding_tlc.is_none())
}

fn link_has_active_traffic(harness: &Harness, a: usize, b: usize) -> bool {
    [(a, b), (b, a)].into_iter().any(|(node, peer)| {
        let Ok(store) = harness.store(node) else {
            return false;
        };
        let peer_key = harness.peers[peer];
        store
            .get_channel_ids_by_pubkey(&peer_key)
            .into_iter()
            .any(|channel_id| {
                harness.channel(node, &channel_id).is_some_and(|st| {
                    st.any_tlc_pending()
                        || st.tlc_state.waiting_ack
                        || !matches!(st.state, fnn::fiber::ChannelState::ChannelReady)
                })
            })
    })
}

fn link_has_bidirectional_tlc_traffic(harness: &Harness, a: usize, b: usize) -> bool {
    [(a, b), (b, a)].into_iter().all(|(node, peer)| {
        let Ok(store) = harness.store(node) else {
            return false;
        };
        let peer_key = harness.peers[peer];
        store
            .get_channel_ids_by_pubkey(&peer_key)
            .into_iter()
            .any(|channel_id| {
                harness
                    .channel(node, &channel_id)
                    .is_some_and(|st| st.any_tlc_pending())
            })
    })
}

fn node_has_active_traffic(harness: &Harness, node: usize) -> bool {
    let Ok(store) = harness.store(node) else {
        return false;
    };
    store
        .get_channel_states(None)
        .into_iter()
        .any(|(_, ch_id, ch_state)| {
            if !matches!(
                ch_state,
                fnn::fiber::ChannelState::ChannelReady | fnn::fiber::ChannelState::Closed(_)
            ) {
                return true;
            }
            if matches!(ch_state, fnn::fiber::ChannelState::Closed(_)) {
                return false;
            }
            harness
                .channel(node, &ch_id)
                .is_some_and(|st| st.any_tlc_pending() || st.tlc_state.waiting_ack)
        })
}

fn find_channel_for_restarting_node(harness: &Harness, node: usize) -> Option<Hash256> {
    let target_key = harness.peers[node];
    for peer in 0..harness.peers.len() {
        if peer == node || !harness.node_available(peer) {
            continue;
        }
        let Ok(store) = harness.store(peer) else {
            continue;
        };
        let mut ids = store.get_channel_ids_by_pubkey(&target_key);
        ids.sort();
        for channel_id in ids {
            if harness
                .channel(peer, &channel_id)
                .is_some_and(|st| matches!(st.state, fnn::fiber::ChannelState::ChannelReady))
            {
                return Some(channel_id);
            }
        }
    }
    None
}

fn find_online_channel(harness: &Harness, from: usize, to: usize) -> Option<(Hash256, Value)> {
    let store = harness.store(from).ok()?;
    let peer_key = harness.peers[to];
    for channel_id in store.get_channel_ids_by_pubkey(&peer_key) {
        if !harness.channel_online(from, to, &channel_id) {
            continue;
        }
        let state = harness.channel(from, &channel_id)?;
        let valid_nonce = state
            .session
            .remote_nonce
            .clone()
            .or_else(|| state.session.bootstrap_remote_nonce.clone())?;
        let nonce_json = serde_json::to_value(ChannelReadyV2 {
            channel_id,
            next_commitment_number: 0,
            next_commitment_nonce: valid_nonce,
        })
        .ok()?
        .get("next_commitment_nonce")?
        .clone();
        return Some((channel_id, nonce_json));
    }
    None
}

fn build_protocol_fuzz_burst(
    rng: &mut SimPrng,
    channel_id: Hash256,
    nonce_json: &Value,
) -> Result<Vec<InjectedWireAction>> {
    let count = rng.random_range(4..=8);
    let now_ms = fnn::now_timestamp_as_millis_u64();
    let mut actions = Vec::with_capacity(count);
    for idx in 0..count {
        let frame = match rng.random_range(0..15) {
            // 0: Zero-amount AddTlc.
            0 => FiberMessage::add_tlc(AddTlc {
                channel_id,
                tlc_id: 90_000 + rng.random_range(0..10_000),
                amount: 0,
                payment_hash: Hash256::from(rng.random::<[u8; 32]>()),
                expiry: now_ms.saturating_add(3_600_000),
                hash_algorithm: HashAlgorithm::CkbHash,
                onion_packet: None,
            }),
            // 1: Expired AddTlc.
            1 => FiberMessage::add_tlc(AddTlc {
                channel_id,
                tlc_id: 100_000 + rng.random_range(0..10_000),
                amount: 100_000_000,
                payment_hash: Hash256::from(rng.random::<[u8; 32]>()),
                expiry: 1,
                hash_algorithm: HashAlgorithm::CkbHash,
                onion_packet: None,
            }),
            // 2: Oversized-expiry Sha256 AddTlc.
            2 => FiberMessage::add_tlc(AddTlc {
                channel_id,
                tlc_id: 110_000 + rng.random_range(0..10_000),
                amount: u128::MAX / 2,
                payment_hash: Hash256::from(rng.random::<[u8; 32]>()),
                expiry: u64::MAX - 1,
                hash_algorithm: HashAlgorithm::Sha256,
                onion_packet: None,
            }),
            // 3: Nonexistent-id RemoveTlc (Fulfill).
            3 => FiberMessage::remove_tlc(RemoveTlc {
                channel_id,
                tlc_id: 900_000 + rng.random_range(0..10_000),
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: Hash256::from(rng.random::<[u8; 32]>()),
                }),
            }),
            // 4: Nonexistent-id RemoveTlc (Fail).
            4 => FiberMessage::remove_tlc(RemoveTlc {
                channel_id,
                tlc_id: 910_000 + rng.random_range(0..10_000),
                reason: RemoveTlcReason::RemoveTlcFail(fnn::fiber_types::TlcErrPacket::new(
                    fnn::fiber_types::TlcErr::new(
                        fnn::fiber_types::TlcErrorCode::TemporaryChannelFailure,
                    ),
                    &[0x42u8; 32],
                )),
            }),
            // 5: Bogus commitment_number CommitmentSignedV2.
            5 => {
                let sig_bytes = [0x11u8; 32];
                let forged_cs: CommitmentSignedV2 = serde_json::from_value(json!({
                    "channel_id": channel_id,
                    "commitment_number": 99_000u64 + idx as u64,
                    "funding_tx_partial_signature": sig_bytes,
                    "funding_nonce": nonce_json.clone(),
                    "revocation_nonce": nonce_json.clone(),
                }))?;
                FiberMessage::commitment_signed_v2(forged_cs)
            }
            // 6: Unsolicited ClosingSignedV2.
            6 => {
                let sig_bytes = [0x22u8; 32];
                let unsolicited_close: ClosingSignedV2 = serde_json::from_value(json!({
                    "channel_id": channel_id,
                    "partial_signature": sig_bytes,
                }))?;
                FiberMessage::closing_signed_v2(unsolicited_close)
            }
            // 7: Unsolicited ReestablishChannelV2.
            7 => {
                let unsolicited_reestablish: ReestablishChannelV2 =
                    serde_json::from_value(json!({
                        "channel_id": channel_id,
                        "next_commitment_number": 99_000u64 + idx as u64,
                        "next_ack_number": 99_000u64 + idx as u64,
                        "next_local_commitment_nonce": nonce_json.clone(),
                    }))?;
                FiberMessage::reestablish_channel_v2(unsolicited_reestablish)
            }
            // 8: Stale-timestamp / unknown-channel UpdateTlcInfo (must be rejected without
            //    mutating live channel routing fees).
            8 => FiberMessage::ChannelNormalOperation(
                fnn::fiber::types::FiberChannelMessage::UpdateTlcInfo(
                    fnn::fiber::types::UpdateTlcInfo {
                        channel_id: if rng.random() {
                            channel_id
                        } else {
                            Hash256::from(rng.random::<[u8; 32]>())
                        },
                        timestamp: 0,
                        channel_flags: fnn::fiber::types::ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 0,
                        tlc_minimum_value: u128::MAX,
                        tlc_fee_proportional_millionths: u128::MAX,
                    },
                ),
            ),
            // 9: Unsolicited TxAbort on live channel.
            9 => FiberMessage::ChannelNormalOperation(
                fnn::fiber::types::FiberChannelMessage::TxAbort(fnn::fiber::types::TxAbort {
                    channel_id,
                    message: b"fuzz-unsolicited-abort".to_vec(),
                }),
            ),
            // 10: Unsolicited TxCompleteV2 on live channel.
            10 => {
                let sig_bytes = [0x11u8; 32];
                let cs: CommitmentSignedV2 = serde_json::from_value(json!({
                    "channel_id": channel_id,
                    "commitment_number": 1u64,
                    "funding_tx_partial_signature": sig_bytes,
                    "funding_nonce": nonce_json.clone(),
                    "revocation_nonce": nonce_json.clone(),
                }))?;
                FiberMessage::ChannelNormalOperation(
                    fnn::fiber::types::FiberChannelMessage::TxCompleteV2(
                        fnn::fiber::types::TxCompleteV2 {
                            channel_id,
                            initial_commitment_nonce: cs.funding_nonce,
                        },
                    ),
                )
            }
            // 11: Unsolicited ChannelReadyV2 on live channel.
            11 => {
                let sig_bytes = [0x11u8; 32];
                let cs: CommitmentSignedV2 = serde_json::from_value(json!({
                    "channel_id": channel_id,
                    "commitment_number": 1u64,
                    "funding_tx_partial_signature": sig_bytes,
                    "funding_nonce": nonce_json.clone(),
                    "revocation_nonce": nonce_json.clone(),
                }))?;
                FiberMessage::ChannelNormalOperation(
                    fnn::fiber::types::FiberChannelMessage::ChannelReadyV2(
                        fnn::fiber::types::ChannelReadyV2 {
                            channel_id,
                            next_commitment_number: 1,
                            next_commitment_nonce: cs.funding_nonce,
                        },
                    ),
                )
            }
            // 12: Unsolicited ShutdownV2 on unknown channel with zero fee rate.
            12 => {
                let sig_bytes = [0x11u8; 32];
                let cs: CommitmentSignedV2 = serde_json::from_value(json!({
                    "channel_id": channel_id,
                    "commitment_number": 1u64,
                    "funding_tx_partial_signature": sig_bytes,
                    "funding_nonce": nonce_json.clone(),
                    "revocation_nonce": nonce_json.clone(),
                }))?;
                FiberMessage::ChannelNormalOperation(
                    fnn::fiber::types::FiberChannelMessage::ShutdownV2(
                        fnn::fiber::types::ShutdownV2 {
                            channel_id: Hash256::from(rng.random::<[u8; 32]>()),
                            close_script: ckb_types::packed::Script::default(),
                            fee_rate: 0,
                            closing_nonce: cs.funding_nonce,
                        },
                    ),
                )
            }
            // 13: Unknown-channel TxAbort burst.
            13 => FiberMessage::ChannelNormalOperation(
                fnn::fiber::types::FiberChannelMessage::TxAbort(fnn::fiber::types::TxAbort {
                    channel_id: Hash256::from(rng.random::<[u8; 32]>()),
                    message: b"fuzz-unknown-ch".to_vec(),
                }),
            ),
            // 14: Bogus RemoveTlc on unknown channel.
            _ => FiberMessage::remove_tlc(RemoveTlc {
                channel_id: Hash256::from(rng.random::<[u8; 32]>()),
                tlc_id: 777_000 + idx as u64,
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: Hash256::from(rng.random::<[u8; 32]>()),
                }),
            }),
        };
        actions.push(InjectedWireAction::SendFrame(frame));
    }
    Ok(actions)
}

fn blocks_open(target: Target, a: usize, b: usize) -> bool {
    target.touches_unordered_link(a, b) || target == Target::Node(a) || target == Target::Node(b)
}

#[cfg(test)]
mod tests {
    use super::{blocks_open, Target};

    #[test]
    fn opening_waits_for_existing_endpoint_and_link_faults() {
        for target in [Target::Node(2), Target::Node(5), Target::Link(2, 5)] {
            assert!(blocks_open(target, 5, 2));
        }
        for target in [Target::Node(1), Target::Link(1, 2), Target::Link(5, 6)] {
            assert!(!blocks_open(target, 2, 5));
        }
    }
}
