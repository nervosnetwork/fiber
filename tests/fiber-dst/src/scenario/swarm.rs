use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use ckb_types::core::EpochNumberWithFraction;
use ckb_types::prelude::{Builder, Entity, Pack};
use fnn::fiber::channel::{
    ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, UpdateCommand,
    DEFAULT_COMMITMENT_FEE_RATE, DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT,
    MIN_COMMITMENT_DELAY_EPOCHS,
};
use fnn::fiber::config::DEFAULT_HOLD_TLC_TIMEOUT;
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::network::{get_chain_hash, SendPaymentResponse};
use fnn::fiber::payment::{PaymentSessionExt, SendPaymentCommand};
use fnn::fiber::types::{ChannelFlags, FiberMessage, OpenChannelV2};
use fnn::fiber::{
    FiberActorCommand, Hash256, HashAlgorithm, PaymentSession, PaymentStatus, Privkey,
};
use fnn::invoice::{
    CancelInvoiceError, CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore,
    SettleInvoiceError,
};
use fnn::simulation;
use rand::{rngs::StdRng, Rng, SeedableRng};
use secp256k1::SECP256K1;
use tokio::sync::oneshot;

use crate::host::{InjectedWireAction, NAMES};

use super::{
    faults::{schedule_fault_windows, Fault, FaultWindow, Injection},
    funding::Edge,
    Driver, FUNDING_AMOUNT, PHASE_TICKS, TICK,
};

pub(crate) mod config;
mod ledger;
pub(crate) mod probes;
pub(super) mod random;
mod random_probes;
#[cfg(test)]
mod random_tests;
pub(crate) mod workload;
pub use config::{with_probe_budget, ProbeBudget};
pub(crate) use config::{SwarmConfig, SwarmFiberOverrides};
use ledger::Ledger;
pub use probes::{ProbeBudgetScheduler, TAIL_PROBE_SCHEDULED_PREFIX};

const RELAY_FEE_PPM: u128 = 1_000;
pub(super) const MUTATED_RELAY_FEE_PPM: u128 = RELAY_FEE_PPM + 500;
// Distinct from `DEFAULT_TLC_EXPIRY_DELTA` (4h) while remaining inside
// `[MIN_TLC_EXPIRY_DELTA (2h40m), DEFAULT_TLC_EXPIRY_DELTA (4h)]` so `NetworkGraph::find_path`
// still routes multihop payments over channels mutated mid-wave.
// Distinct from default/config deltas while staying above the heterogeneous
// `commitment_delay_epoch` ceiling (1.4 epochs -> 13_440_000 ms in release) so
// clock-skewed gossip caches cannot leave post-chaos recovery routes unroutable.
const MUTATED_TLC_EXPIRY_DELTA_MS: u64 = fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA - 180_000;
const MUTATED_TLC_MIN_VALUE: u128 = 1_000;
const MPP_AMOUNT: u128 = FUNDING_AMOUNT * 6 / 5;
const MAX_ONCHAIN_DRAIN_MS: u128 = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Direct,
    Multihop,
    Mpp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::scenario) enum HoldAction {
    Settle,
    Cancel,
    Expire,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HoldPlan {
    action: HoldAction,
    delay_ticks: usize,
    release_after_tick: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HoldState {
    None,
    WaitingReceived,
    TriggeredAt(usize),
    Dispatched(usize),
    Acknowledged,
}

struct Order {
    tick: usize,
    from: usize,
    to: usize,
    kind: Kind,
    amount: u128,
    amountless: bool,
    hold: Option<HoldPlan>,
    hash_algorithm: HashAlgorithm,
    with_custom_records: bool,
    tlc_expiry_limit: Option<u64>,
    timeout: Option<u64>,
    max_fee_amount: Option<u128>,
    pinned_channel_outpoint: Option<ckb_types::packed::OutPoint>,
}

struct Payment {
    order: Order,
    hash: Hash256,
    preimage: Option<Hash256>,
    invoice: String,
    admission: Admission,
    hold_state: HoldState,
    hold_reply: Option<HoldReply>,
}

enum HoldReply {
    Settle(oneshot::Receiver<Result<(), SettleInvoiceError>>),
    Cancel(oneshot::Receiver<Result<(), CancelInvoiceError>>),
}

impl HoldReply {
    fn try_recv(&mut self) -> Result<Result<(), String>, oneshot::error::TryRecvError> {
        match self {
            Self::Settle(reply) => reply
                .try_recv()
                .map(|result| result.map_err(|e| e.to_string())),
            Self::Cancel(reply) => reply
                .try_recv()
                .map(|result| result.map_err(|e| e.to_string())),
        }
    }
}

enum Admission {
    Scheduled,
    DryRunPending {
        rx: oneshot::Receiver<Result<SendPaymentResponse, String>>,
        max_parts: u64,
        custom_records: Option<fnn::fiber_types::PaymentCustomRecords>,
    },
    BuildRouterPending {
        rx: oneshot::Receiver<Result<fnn::fiber::network::PaymentRouter, String>>,
        max_parts: u64,
        custom_records: Option<fnn::fiber_types::PaymentCustomRecords>,
    },
    Submitted(oneshot::Receiver<Result<SendPaymentResponse, String>>),
    Accepted,
    Rejected,
    ReplyLost,
}

struct WaveResult {
    peak: usize,
    fault_overlapped_payment: bool,
    max_concurrent_faults: usize,
    distinct_fault_categories: usize,
}

enum InWaveUpdateState {
    Idle {
        next_tick: usize,
    },
    AwaitOverflow {
        sender: usize,
        receiver: usize,
        channel: Hash256,
        before_enabled: bool,
        before_fee: u128,
        rx: oneshot::Receiver<Result<(), String>>,
        deadline_tick: usize,
    },
    AwaitDisable {
        sender: usize,
        receiver: usize,
        channel: Hash256,
        rx: oneshot::Receiver<Result<(), String>>,
        deadline_tick: usize,
    },
    AwaitEnable {
        sender: usize,
        receiver: usize,
        channel: Hash256,
        rx: oneshot::Receiver<Result<(), String>>,
        deadline_tick: usize,
    },
    Done,
}

enum InWaveOfferState {
    Idle {
        next_tick: usize,
    },
    AwaitValidInject {
        from: usize,
        to: usize,
        valid_offer_id: Hash256,
        invalid_offer_id: Hash256,
        base_open: Box<OpenChannelV2>,
        sent_before: u64,
        guard: Option<Injection>,
        deadline_tick: usize,
    },
    AwaitValidAdmitted {
        from: usize,
        to: usize,
        valid_offer_id: Hash256,
        invalid_offer_id: Hash256,
        base_open: Box<OpenChannelV2>,
        deadline_tick: usize,
    },
    AwaitInvalidInject {
        from: usize,
        to: usize,
        to_generation: u64,
        valid_offer_id: Hash256,
        invalid_offer_id: Hash256,
        sent_before: u64,
        guard: Option<Injection>,
        deadline_tick: usize,
    },
    AwaitInvalidChecked {
        from: usize,
        to: usize,
        to_generation: u64,
        valid_offer_id: Hash256,
        invalid_offer_id: Hash256,
        check_tick: usize,
    },
    Done,
}

#[allow(clippy::large_enum_variant)]
enum InWaveConflictRpcState {
    Idle {
        retries: u8,
    },
    AwaitReplies {
        payment_idx: usize,
        node: usize,
        hash: Hash256,
        settle_rx: Option<oneshot::Receiver<Result<(), SettleInvoiceError>>>,
        cancel_rx: Option<oneshot::Receiver<Result<(), CancelInvoiceError>>>,
        settle_ok: Option<bool>,
        cancel_ok: Option<bool>,
        deadline_tick: usize,
        retries: u8,
    },
    Done,
}

enum InWaveCoopCloseState {
    Idle {
        next_tick: usize,
        retries: u8,
    },
    AwaitShutdownReply {
        channel: Hash256,
        funding_tx: Hash256,
        has_tlc: bool,
        rx: oneshot::Receiver<Result<(), String>>,
        deadline_tick: usize,
        retries: u8,
    },
    AwaitConfirmed {
        channel: Hash256,
        funding_tx: Hash256,
        has_tlc: bool,
        deadline_tick: usize,
    },
    ObserveConfirmed {
        funding_tx: Hash256,
        has_tlc: bool,
    },
    Done,
}

struct ForceCloseCompoundFault {
    partition: super::faults::Injection,
    secondary_fault: Option<super::faults::Injection>,
    reserved: Option<(usize, super::faults::FaultCategory)>,
    closer: usize,
    peer: usize,
}

impl ForceCloseCompoundFault {
    fn heal(self, driver: &mut super::Driver) {
        self.partition.heal(&mut driver.runtime);
        if let Some(secondary) = self.secondary_fault {
            secondary.heal(&mut driver.runtime);
        }
        if let Some((node, cat)) = self.reserved {
            if let Some(chaos) = driver.chaos.as_mut() {
                chaos.release_external(node, cat);
            }
        }
        driver.set_node_clock_skew(self.closer, 0);
        driver.set_node_clock_skew(self.peer, 0);
    }
}

enum InWaveForceCloseState {
    Idle {
        next_tick: usize,
        retries: u8,
    },
    AwaitShutdownReply {
        closer: usize,
        peer: usize,
        channel: Hash256,
        funding_tx: Hash256,
        rx: oneshot::Receiver<Result<(), String>>,
        deadline_tick: usize,
        retries: u8,
        compound_fault: Option<ForceCloseCompoundFault>,
    },
    AwaitCommitmentConfirmed {
        closer: usize,
        peer: usize,
        channel: Hash256,
        funding_tx: Hash256,
        deadline_tick: usize,
        retries: u8,
        compound_fault: Option<ForceCloseCompoundFault>,
    },
    ReorgHold {
        closer: usize,
        peer: usize,
        commitment: Hash256,
        funding_tx: Hash256,
        first_block: u64,
        remine_tick: usize,
        compound_fault: Option<ForceCloseCompoundFault>,
    },
    Done,
}

/// Reusable deterministic scheduler that fires concurrent subsystem chaos operations
/// (`UpdateChannel` fee-overflow + disable/enable, gossip `BroadcastMessagesFilter(Cursor::max())`
/// Non-blocking tick-driven scheduler that injects concurrent subsystem chaos ops (`UpdateChannel`
/// fee-overflow + disable/re-enable propagation and pending-offer admission/rejection) WHILE
/// payments, crashes, partitions, and disk faults are actively in flight.
pub(super) struct InWaveChaosScheduler {
    rng: StdRng,
    edges: Vec<(usize, usize, Hash256, Hash256)>,
    hot_link: Option<(usize, usize)>,
    hot_ramp_ticks: usize,
    update_state: InWaveUpdateState,
    update_cycles_done: u8,
    disabled_channels: BTreeSet<(usize, Hash256)>,
    mutated_expiry_channels: BTreeSet<(usize, Hash256)>,
    offer_state: InWaveOfferState,
    conflict_rpc_state: InWaveConflictRpcState,
    force_close_state: InWaveForceCloseState,
    coop_close_state: InWaveCoopCloseState,
    in_flight_ops: usize,
    gossip_flood_done: bool,
    clock_skew_applied: bool,
    clock_jump_done: bool,
}

impl InWaveChaosScheduler {
    pub(super) fn new(
        seed: u64,
        edges: &[Edge],
        hot_link: Option<(usize, usize)>,
        hot_ramp_ticks: usize,
    ) -> Self {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x696e_7761_7665_6368);
        let update_tick = rng.random_range(2..=8);
        let offer_tick = rng.random_range(3..=10);
        let fc_tick = rng.random_range(6..=14);
        let cc_tick = rng.random_range(10..=20);
        Self {
            rng,
            edges: edges
                .iter()
                .map(|e| (e.sender, e.receiver, e.channel, e.funding_tx))
                .collect(),
            hot_link: hot_link.map(|(a, b)| (a.min(b), a.max(b))),
            hot_ramp_ticks,
            update_state: InWaveUpdateState::Idle {
                next_tick: update_tick,
            },
            update_cycles_done: 0,
            disabled_channels: BTreeSet::new(),
            mutated_expiry_channels: BTreeSet::new(),
            offer_state: InWaveOfferState::Idle {
                next_tick: offer_tick,
            },
            conflict_rpc_state: InWaveConflictRpcState::Idle { retries: 0 },
            force_close_state: InWaveForceCloseState::Idle {
                next_tick: fc_tick,
                retries: 0,
            },
            coop_close_state: InWaveCoopCloseState::Idle {
                next_tick: cc_tick,
                retries: 0,
            },
            in_flight_ops: 0,
            gossip_flood_done: false,
            clock_skew_applied: false,
            clock_jump_done: false,
        }
    }

    fn force_close_channel(&self) -> Option<Hash256> {
        match &self.force_close_state {
            InWaveForceCloseState::AwaitShutdownReply { channel, .. }
            | InWaveForceCloseState::AwaitCommitmentConfirmed { channel, .. } => Some(*channel),
            _ => None,
        }
    }

    fn coop_close_channel(&self) -> Option<Hash256> {
        match &self.coop_close_state {
            InWaveCoopCloseState::AwaitShutdownReply { channel, .. }
            | InWaveCoopCloseState::AwaitConfirmed { channel, .. } => Some(*channel),
            _ => None,
        }
    }

    fn has_active_close(&self) -> bool {
        matches!(
            self.force_close_state,
            InWaveForceCloseState::AwaitShutdownReply { .. }
                | InWaveForceCloseState::AwaitCommitmentConfirmed { .. }
                | InWaveForceCloseState::ReorgHold { .. }
        ) || matches!(
            self.coop_close_state,
            InWaveCoopCloseState::AwaitShutdownReply { .. }
                | InWaveCoopCloseState::AwaitConfirmed { .. }
        )
    }

    fn advance(
        &mut self,
        driver: &mut Driver,
        tick: usize,
        in_flight: usize,
        payments: &mut [Payment],
    ) -> Result<()> {
        self.advance_update_channel(driver, tick, in_flight)?;
        self.advance_pending_offer(driver, tick, in_flight)?;
        self.advance_compound_adversarial(driver, tick, in_flight, payments)?;
        self.advance_force_close(driver, tick, in_flight)?;
        self.advance_coop_close(driver, tick, in_flight)?;
        // Drive live GossipActor maintenance (`ChannelUpdate` & `BroadcastMessagesFilter` active
        // sync over real Turmoil TCP) periodically during active payment waves.
        if in_flight > 0 && tick > 0 && tick.is_multiple_of(10) {
            let mut ticked = false;
            let node_count = driver.runtime.peers.len();
            for n in 0..node_count {
                if driver.runtime.node_available(n) {
                    if let Some(gossip) = driver
                        .runtime
                        .nodes
                        .borrow()
                        .get(n)
                        .and_then(|s| s.node.as_ref())
                        .and_then(|live| live.gossip.clone())
                    {
                        let _ = gossip.tick_maintenance();
                        ticked = true;
                    }
                }
            }
            if ticked {
                driver.coverage.hit("in_wave_gossip_maintenance_tick");
            }
        }
        Ok(())
    }

    fn advance_compound_adversarial(
        &mut self,
        driver: &mut Driver,
        tick: usize,
        in_flight: usize,
        payments: &mut [Payment],
    ) -> Result<()> {
        // 1. In-wave Gossip / channel-state broadcast check while payments & Chaos are in flight.
        if !self.gossip_flood_done && (in_flight > 0 || tick >= 12) {
            self.gossip_flood_done = true;
            let node_count = driver.runtime.peers.len();
            for n in 0..node_count {
                if driver.runtime.node_available(n) {
                    if let Some(actor) = driver
                        .runtime
                        .nodes
                        .borrow()
                        .get(n)
                        .and_then(|s| s.node.as_ref())
                        .map(|live| live.actor.clone())
                    {
                        let _ = actor.cast(fnn::fiber::NetworkActorMessage::Fiber(
                            fnn::fiber::FiberActorMessage::Command(
                                FiberActorCommand::CheckChannels,
                            ),
                        ));
                    }
                }
            }
            driver.coverage.hit("in_wave_gossip_flood");
        }

        // 2. In-wave multi-node asymmetric clock skew + mid-flight NTP jump (kept within
        //    gossip's 60s future-timestamp drift bound so peers aren't permanently banned;
        //    preserves continuous `NodeSimClock` profiles on nodes that already carry one).
        if !self.clock_skew_applied && tick >= 4 && in_flight > 0 {
            self.clock_skew_applied = true;
            let n = driver.runtime.peers.len();
            if n >= 2 {
                let a = self.rng.random_range(0..n);
                let b = (a + 1) % n;
                if driver.runtime.lsp_node != Some(a) && !driver.has_continuous_node_clock(a) {
                    driver.set_node_clock_skew(a, 20_000);
                }
                if driver.runtime.lsp_node != Some(b) && !driver.has_continuous_node_clock(b) {
                    driver.set_node_clock_skew(b, -20_000);
                }
            }
        } else if self.clock_skew_applied && !self.clock_jump_done && tick >= 10 {
            self.clock_jump_done = true;
            let n = driver.runtime.peers.len();
            if n >= 2 {
                let a = self.rng.random_range(0..n);
                if driver.runtime.lsp_node != Some(a) && !driver.has_continuous_node_clock(a) {
                    let jump = if self.rng.random() { 15_000 } else { -15_000 };
                    driver.set_node_clock_skew(a, jump);
                }
            }
            driver.coverage.hit("in_wave_clock_skew_jump");
        }

        // 3. Same-tick conflicting RPC race: SettleInvoice + CancelInvoice on a REAL active
        //    non-Expire manual hold TLC in `Received` state, asserting they never BOTH succeed.
        let current = std::mem::replace(&mut self.conflict_rpc_state, InWaveConflictRpcState::Done);
        self.conflict_rpc_state = match current {
            InWaveConflictRpcState::Done => InWaveConflictRpcState::Done,
            InWaveConflictRpcState::Idle { retries } => {
                if tick < 8 {
                    InWaveConflictRpcState::Idle { retries }
                } else if let Some((idx, node, hash, pre)) =
                    payments.iter().enumerate().find_map(|(idx, p)| {
                        let hold = p.order.hold?;
                        if !matches!(hold.action, HoldAction::Settle | HoldAction::Cancel) {
                            return None;
                        }
                        if !matches!(p.admission, Admission::Accepted | Admission::ReplyLost) {
                            return None;
                        }
                        let pre = p.preimage?;
                        if p.hold_reply.is_some()
                            || !matches!(
                                p.hold_state,
                                HoldState::WaitingReceived | HoldState::TriggeredAt(_)
                            )
                            || !driver.runtime.node_available(p.order.to)
                        {
                            return None;
                        }
                        let inv_status = driver
                            .runtime
                            .store(p.order.to)
                            .ok()
                            .and_then(|s| s.get_invoice_status(&p.hash));
                        (inv_status == Some(CkbInvoiceStatus::Received))
                            .then_some((idx, p.order.to, p.hash, pre))
                    })
                {
                    let settle_first: bool = self.rng.random();
                    let (settle_rx, cancel_rx) = if settle_first {
                        let s = driver
                            .runtime
                            .request(node, |reply| {
                                FiberActorCommand::SettleInvoice(hash, pre, reply)
                            })
                            .ok();
                        let c = driver
                            .runtime
                            .request(node, |reply| FiberActorCommand::CancelInvoice(hash, reply))
                            .ok();
                        (s, c)
                    } else {
                        let c = driver
                            .runtime
                            .request(node, |reply| FiberActorCommand::CancelInvoice(hash, reply))
                            .ok();
                        let s = driver
                            .runtime
                            .request(node, |reply| {
                                FiberActorCommand::SettleInvoice(hash, pre, reply)
                            })
                            .ok();
                        (s, c)
                    };
                    payments[idx].hold_state = HoldState::Dispatched(tick);
                    driver.coverage.hit("in_wave_conflicting_rpc");
                    InWaveConflictRpcState::AwaitReplies {
                        payment_idx: idx,
                        node,
                        hash,
                        settle_rx,
                        cancel_rx,
                        settle_ok: None,
                        cancel_ok: None,
                        deadline_tick: tick + 40,
                        retries,
                    }
                } else if tick >= 30
                    && !payments.iter().any(|p| {
                        matches!(
                            p.order.hold,
                            Some(HoldPlan {
                                action: HoldAction::Settle | HoldAction::Cancel,
                                ..
                            })
                        )
                    })
                {
                    InWaveConflictRpcState::Done
                } else {
                    InWaveConflictRpcState::Idle { retries }
                }
            }
            InWaveConflictRpcState::AwaitReplies {
                payment_idx,
                node,
                hash,
                mut settle_rx,
                mut cancel_rx,
                mut settle_ok,
                mut cancel_ok,
                deadline_tick,
                retries,
            } => {
                if let Some(rx) = settle_rx.as_mut() {
                    match rx.try_recv() {
                        Ok(Ok(())) => {
                            settle_ok = Some(true);
                            settle_rx = None;
                        }
                        Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {
                            settle_ok = Some(false);
                            settle_rx = None;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                } else if settle_ok.is_none() {
                    settle_ok = Some(false);
                }
                if let Some(rx) = cancel_rx.as_mut() {
                    match rx.try_recv() {
                        Ok(Ok(())) => {
                            cancel_ok = Some(true);
                            cancel_rx = None;
                        }
                        Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {
                            cancel_ok = Some(false);
                            cancel_rx = None;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                } else if cancel_ok.is_none() {
                    cancel_ok = Some(false);
                }
                if settle_ok == Some(true) && cancel_ok == Some(true) {
                    driver
                        .coverage
                        .record_never_violation("never:double_settlement");
                    bail!(
                        "in-wave conflicting RPC double-settlement on {} hash={hash}: SettleInvoice and CancelInvoice BOTH succeeded",
                        NAMES[node]
                    );
                }
                if (settle_ok.is_some() && cancel_ok.is_some()) || tick > deadline_tick {
                    if settle_ok == Some(true) || cancel_ok == Some(true) {
                        payments[payment_idx].hold_state = HoldState::Acknowledged;
                        driver.coverage.hit("in_wave_conflicting_rpc_real_hold_tlc");
                        InWaveConflictRpcState::Done
                    } else if retries < 4 {
                        InWaveConflictRpcState::Idle {
                            retries: retries + 1,
                        }
                    } else {
                        InWaveConflictRpcState::Done
                    }
                } else {
                    InWaveConflictRpcState::AwaitReplies {
                        payment_idx,
                        node,
                        hash,
                        settle_rx,
                        cancel_rx,
                        settle_ok,
                        cancel_ok,
                        deadline_tick,
                        retries,
                    }
                }
            }
        };
        Ok(())
    }

    fn advance_force_close(
        &mut self,
        driver: &mut Driver,
        tick: usize,
        in_flight: usize,
    ) -> Result<()> {
        let current = std::mem::replace(&mut self.force_close_state, InWaveForceCloseState::Done);
        self.force_close_state = match current {
            InWaveForceCloseState::Done => InWaveForceCloseState::Done,
            InWaveForceCloseState::Idle { next_tick, retries } => {
                if driver.runtime.watchtowers.is_none()
                    || tick < next_tick
                    || (in_flight == 0 && tick < next_tick + 20)
                {
                    InWaveForceCloseState::Idle { next_tick, retries }
                } else {
                    let mut total_per_link: std::collections::BTreeMap<(usize, usize), usize> =
                        std::collections::BTreeMap::new();
                    let mut online_per_link: std::collections::BTreeMap<(usize, usize), usize> =
                        std::collections::BTreeMap::new();
                    for &(s, r, ch, _) in &self.edges {
                        let key = (s.min(r), s.max(r));
                        *total_per_link.entry(key).or_default() += 1;
                        if driver.runtime.channel_online(s, r, &ch) {
                            *online_per_link.entry(key).or_default() += 1;
                        }
                    }
                    let allow_single_non_bridge = tick >= next_tick + 24;
                    if total_per_link.values().all(|&cnt| cnt < 2) && !allow_single_non_bridge {
                        InWaveForceCloseState::Idle { next_tick, retries }
                    } else {
                        let mut node_degree: std::collections::BTreeMap<usize, usize> =
                            std::collections::BTreeMap::new();
                        for (&(u, v), &cnt) in &online_per_link {
                            if cnt > 0 {
                                *node_degree.entry(u).or_default() += 1;
                                *node_degree.entry(v).or_default() += 1;
                            }
                        }
                        let update_ch = match &self.update_state {
                            InWaveUpdateState::AwaitOverflow { channel, .. }
                            | InWaveUpdateState::AwaitDisable { channel, .. }
                            | InWaveUpdateState::AwaitEnable { channel, .. } => Some(*channel),
                            _ => None,
                        };
                        let relax_tower_drain =
                            tick >= next_tick + 20 || self.rng.random_ratio(3, 10);
                        let candidates: Vec<(usize, usize, Hash256, Hash256, bool)> = self
                            .edges
                            .iter()
                            .copied()
                            .filter_map(|(s, r, ch, ftx)| {
                                let key = (s.min(r), s.max(r));
                                let link_online = online_per_link.get(&key).copied().unwrap_or(0);
                                let non_bridge_ok = allow_single_non_bridge
                                    && link_online >= 1
                                    && node_degree.get(&s).copied().unwrap_or(0) >= 2
                                    && node_degree.get(&r).copied().unwrap_or(0) >= 2;
                                let coop_ch = self.coop_close_channel();
                                if (tick < self.hot_ramp_ticks && self.hot_link == Some(key))
                                    || (link_online < 2 && !non_bridge_ok)
                                    || self.disabled_channels.contains(&(s, ch))
                                    || update_ch == Some(ch)
                                    || coop_ch == Some(ch)
                                    || !driver.runtime.channel_online(s, r, &ch)
                                    || !driver.runtime.node_available(s)
                                    || !driver.runtime.node_available(r)
                                {
                                    return None;
                                }
                                let towers_drained = relax_tower_drain
                                    || driver.runtime.watchtowers.as_ref().is_none_or(|towers| {
                                        [s, r].into_iter().all(|node| {
                                            towers.get(node).is_none_or(|tower| {
                                                tower.mode != crate::tower::TowerMode::External
                                                    || !*tower.enabled.borrow()
                                                    || tower.pending_forwards() == 0
                                            })
                                        })
                                    });
                                if !towers_drained {
                                    return None;
                                }
                                let has_tlc = driver
                                    .runtime
                                    .channel(s, &ch)
                                    .is_some_and(|st| st.any_tlc_pending());
                                Some((s, r, ch, ftx, has_tlc))
                            })
                            .collect();
                        let picked = candidates.iter().copied().find(|c| c.4).or_else(|| {
                            (tick >= next_tick + 12)
                                .then(|| candidates.first().copied())
                                .flatten()
                        });
                        if let Some((s, r, ch, ftx, _)) = picked {
                            let (mut closer, mut peer) =
                                if self.rng.random() { (s, r) } else { (r, s) };
                            let closer_faulted = |n: usize| {
                                driver.chaos.as_ref().is_some_and(|c| {
                                    c.has_active_node_fault_in(
                                        n,
                                        &[
                                            super::faults::FaultCategory::Crash,
                                            super::faults::FaultCategory::Chain,
                                            super::faults::FaultCategory::Storage,
                                        ],
                                    )
                                })
                            };
                            if closer_faulted(closer) {
                                if !closer_faulted(peer) {
                                    std::mem::swap(&mut closer, &mut peer);
                                } else {
                                    self.force_close_state = InWaveForceCloseState::Idle {
                                        next_tick: tick + 4,
                                        retries,
                                    };
                                    return Ok(());
                                }
                            }
                            if let Ok(rx) = driver.runtime.request(closer, |reply| {
                                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                                    channel_id: ch,
                                    command: ChannelCommand::Shutdown(
                                        fnn::fiber::channel::ShutdownCommand {
                                            close_script: None,
                                            fee_rate: None,
                                            force: true,
                                        },
                                        reply,
                                    ),
                                })
                            }) {
                                let compound_fault = if driver.runtime.lsp_node != Some(closer)
                                    && driver.runtime.lsp_node != Some(peer)
                                    && self.rng.random_bool(0.5)
                                {
                                    match (super::faults::Fault::Partition {
                                        from: closer,
                                        to: peer,
                                        one_way: true,
                                    })
                                    .inject(&mut driver.runtime)
                                    {
                                        Ok(partition) => {
                                            let mag = self.rng.random_range(25_000i64..=45_000i64);
                                            let sign = if self.rng.random() { 1 } else { -1 };
                                            driver.set_node_clock_skew(closer, sign * mag);
                                            driver.set_node_clock_skew(peer, -sign * mag);
                                            let (secondary_fault, reserved) = {
                                                match self.rng.random_range(0..3) {
                                                    0 if driver.runtime.watchtowers.is_some() => {
                                                        let res = driver.chaos.as_mut().and_then(
                                                            |c| {
                                                                c.try_reserve_external(
                                                                    &driver.runtime,
                                                                    peer,
                                                                    super::faults::FaultCategory::Watchtower,
                                                                )
                                                            },
                                                        );
                                                        if let Some(res_node) = res {
                                                            let inj = super::faults::Fault::WatchtowerChain {
                                                                node: peer,
                                                                request: None,
                                                                fault: crate::chain_fault::ChainFault::IndexerLag(
                                                                    self.rng.random_range(1..=4),
                                                                ),
                                                            }
                                                            .inject(&mut driver.runtime)
                                                            .ok();
                                                            if inj.is_some() {
                                                                (
                                                                    inj,
                                                                    Some((
                                                                        res_node,
                                                                        super::faults::FaultCategory::Watchtower,
                                                                    )),
                                                                )
                                                            } else {
                                                                if let Some(c) =
                                                                    driver.chaos.as_mut()
                                                                {
                                                                    c.release_external(
                                                                        res_node,
                                                                        super::faults::FaultCategory::Watchtower,
                                                                    );
                                                                }
                                                                (None, None)
                                                            }
                                                        } else {
                                                            (None, None)
                                                        }
                                                    }
                                                    1 if driver
                                                        .runtime
                                                        .watchtowers
                                                        .as_ref()
                                                        .and_then(|t| t.get(peer))
                                                        .is_some_and(|t| {
                                                            t.mode
                                                                == crate::tower::TowerMode::External
                                                        }) =>
                                                    {
                                                        let res = driver.chaos.as_mut().and_then(
                                                            |c| {
                                                                c.try_reserve_external(
                                                                    &driver.runtime,
                                                                    peer,
                                                                    super::faults::FaultCategory::Watchtower,
                                                                )
                                                            },
                                                        );
                                                        if let Some(res_node) = res {
                                                            let inj = super::faults::Fault::TowerRpc {
                                                                node: peer,
                                                                fault: crate::tower::TowerRpcFault::DelayRequest {
                                                                    method: None,
                                                                    duration: Duration::from_millis(
                                                                        self.rng.random_range(20..=60),
                                                                    ),
                                                                    once: true,
                                                                },
                                                            }
                                                            .inject(&mut driver.runtime)
                                                            .ok();
                                                            if inj.is_some() {
                                                                (
                                                                    inj,
                                                                    Some((
                                                                        res_node,
                                                                        super::faults::FaultCategory::Watchtower,
                                                                    )),
                                                                )
                                                            } else {
                                                                if let Some(c) =
                                                                    driver.chaos.as_mut()
                                                                {
                                                                    c.release_external(
                                                                        res_node,
                                                                        super::faults::FaultCategory::Watchtower,
                                                                    );
                                                                }
                                                                (None, None)
                                                            }
                                                        } else {
                                                            (None, None)
                                                        }
                                                    }
                                                    _ => {
                                                        let res = driver.chaos.as_mut().and_then(
                                                            |c| {
                                                                c.try_reserve_external(
                                                                    &driver.runtime,
                                                                    peer,
                                                                    super::faults::FaultCategory::Storage,
                                                                )
                                                            },
                                                        );
                                                        if let Some(res_node) = res {
                                                            let inj = super::faults::Fault::Sqlite {
                                                                node: peer,
                                                                fault: crate::sqlite_vfs::DiskFault::Busy,
                                                                batch: None,
                                                            }
                                                            .inject(&mut driver.runtime)
                                                            .ok();
                                                            if inj.is_some() {
                                                                (
                                                                    inj,
                                                                    Some((
                                                                        res_node,
                                                                        super::faults::FaultCategory::Storage,
                                                                    )),
                                                                )
                                                            } else {
                                                                if let Some(c) =
                                                                    driver.chaos.as_mut()
                                                                {
                                                                    c.release_external(
                                                                        res_node,
                                                                        super::faults::FaultCategory::Storage,
                                                                    );
                                                                }
                                                                (None, None)
                                                            }
                                                        } else {
                                                            (None, None)
                                                        }
                                                    }
                                                }
                                            };
                                            Some(ForceCloseCompoundFault {
                                                partition,
                                                secondary_fault,
                                                reserved,
                                                closer,
                                                peer,
                                            })
                                        }
                                        Err(_) => None,
                                    }
                                } else {
                                    None
                                };
                                driver.runtime.note(format_args!(
                                    "in-wave mid-flight force-close {}-{} channel={ch} compound_eclipse_skew={}",
                                    NAMES[closer],
                                    NAMES[peer],
                                    compound_fault.is_some()
                                ));
                                InWaveForceCloseState::AwaitShutdownReply {
                                    closer,
                                    peer,
                                    channel: ch,
                                    funding_tx: ftx,
                                    rx,
                                    deadline_tick: tick + 40,
                                    retries,
                                    compound_fault,
                                }
                            } else {
                                InWaveForceCloseState::Idle {
                                    next_tick: tick + 4,
                                    retries,
                                }
                            }
                        } else {
                            InWaveForceCloseState::Idle { next_tick, retries }
                        }
                    }
                }
            }
            InWaveForceCloseState::AwaitShutdownReply {
                closer,
                peer,
                channel,
                funding_tx,
                mut rx,
                deadline_tick,
                retries,
                compound_fault,
            } => match rx.try_recv() {
                Ok(Ok(())) => InWaveForceCloseState::AwaitCommitmentConfirmed {
                    closer,
                    peer,
                    channel,
                    funding_tx,
                    deadline_tick: tick + 240,
                    retries,
                    compound_fault,
                },
                Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {
                    if let Some(cf) = compound_fault {
                        cf.heal(driver);
                    }
                    if retries < 8 {
                        InWaveForceCloseState::Idle {
                            next_tick: tick + 5,
                            retries: retries + 1,
                        }
                    } else {
                        InWaveForceCloseState::Done
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) if tick > deadline_tick => {
                    if let Some(cf) = compound_fault {
                        cf.heal(driver);
                    }
                    if retries < 8 {
                        InWaveForceCloseState::Idle {
                            next_tick: tick + 5,
                            retries: retries + 1,
                        }
                    } else {
                        InWaveForceCloseState::Done
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    InWaveForceCloseState::AwaitShutdownReply {
                        closer,
                        peer,
                        channel,
                        funding_tx,
                        rx,
                        deadline_tick,
                        retries,
                        compound_fault,
                    }
                }
            },
            InWaveForceCloseState::AwaitCommitmentConfirmed {
                closer,
                peer,
                channel,
                funding_tx,
                deadline_tick,
                retries,
                compound_fault,
            } => {
                if let Some(commitment) = driver.runtime.chain.funding_spend(funding_tx) {
                    if driver.runtime.chain.commitment_spend(commitment).is_some() {
                        if let Some(cf) = compound_fault {
                            driver
                                .coverage
                                .hit("in_wave_force_close_eclipse_opposing_skew");
                            cf.heal(driver);
                        }
                        driver.coverage.hit("in_wave_force_close");
                        InWaveForceCloseState::Done
                    } else if let Some(ckb_types::core::tx_pool::TxStatus::Committed(
                        first_block,
                        ..,
                    )) = driver.runtime.chain.tx_status(commitment)
                    {
                        if driver.runtime.chain.reorg_committed_tx(commitment) {
                            InWaveForceCloseState::ReorgHold {
                                closer,
                                peer,
                                commitment,
                                funding_tx,
                                first_block,
                                remine_tick: tick + 3,
                                compound_fault,
                            }
                        } else {
                            if let Some(cf) = compound_fault {
                                driver
                                    .coverage
                                    .hit("in_wave_force_close_eclipse_opposing_skew");
                                cf.heal(driver);
                            }
                            driver.coverage.hit("in_wave_force_close");
                            InWaveForceCloseState::Done
                        }
                    } else if tick > deadline_tick {
                        if let Some(cf) = compound_fault {
                            cf.heal(driver);
                        }
                        if retries < 8 {
                            InWaveForceCloseState::Idle {
                                next_tick: tick + 5,
                                retries: retries + 1,
                            }
                        } else {
                            InWaveForceCloseState::Done
                        }
                    } else {
                        InWaveForceCloseState::AwaitCommitmentConfirmed {
                            closer,
                            peer,
                            channel,
                            funding_tx,
                            deadline_tick,
                            retries,
                            compound_fault,
                        }
                    }
                } else if tick > deadline_tick {
                    if let Some(cf) = compound_fault {
                        cf.heal(driver);
                    }
                    if retries < 8 {
                        InWaveForceCloseState::Idle {
                            next_tick: tick + 5,
                            retries: retries + 1,
                        }
                    } else {
                        InWaveForceCloseState::Done
                    }
                } else {
                    InWaveForceCloseState::AwaitCommitmentConfirmed {
                        closer,
                        peer,
                        channel,
                        funding_tx,
                        deadline_tick,
                        retries,
                        compound_fault,
                    }
                }
            }
            InWaveForceCloseState::ReorgHold {
                closer,
                peer,
                commitment,
                funding_tx,
                first_block,
                remine_tick,
                compound_fault,
            } => {
                if tick < remine_tick {
                    InWaveForceCloseState::ReorgHold {
                        closer,
                        peer,
                        commitment,
                        funding_tx,
                        first_block,
                        remine_tick,
                        compound_fault,
                    }
                } else {
                    if driver.runtime.chain.funding_spend(funding_tx).is_none() {
                        driver.advance_clock_by(10_000);
                        let funding_op = ckb_types::packed::OutPoint::new(funding_tx.into(), 0);
                        let competing = driver.runtime.chain.competing_spends_for(&funding_op);
                        let alt = competing.into_iter().find(|&h| h != commitment);
                        let mut switched_tx = None;
                        if let Some(alt_spend) = alt {
                            if driver
                                .runtime
                                .chain
                                .reorg_to_competing_spend(&funding_op, alt_spend)
                                .is_ok()
                            {
                                driver.coverage.hit("swarm_competing_spend_reorg");
                                switched_tx = Some(alt_spend);
                            }
                        }
                        let final_tx = if let Some(tx) = switched_tx {
                            tx
                        } else {
                            let _ = driver.runtime.chain.propose_staged_tx(commitment);
                            let _ = driver.runtime.chain.commit_staged_tx(commitment);
                            commitment
                        };
                        if let Some(ckb_types::core::tx_pool::TxStatus::Committed(remined, ..)) =
                            driver.runtime.chain.tx_status(final_tx)
                        {
                            if remined > first_block {
                                driver.coverage.hit("in_wave_force_close_reorg");
                            }
                        }
                        let _ = driver.scan_onchain([closer, peer]);
                    }
                    if let Some(cf) = compound_fault {
                        driver
                            .coverage
                            .hit("in_wave_force_close_eclipse_opposing_skew");
                        cf.heal(driver);
                    }
                    driver.coverage.hit("in_wave_force_close");
                    InWaveForceCloseState::Done
                }
            }
        };
        Ok(())
    }

    fn advance_coop_close(
        &mut self,
        driver: &mut Driver,
        tick: usize,
        in_flight: usize,
    ) -> Result<()> {
        let current = std::mem::replace(&mut self.coop_close_state, InWaveCoopCloseState::Done);
        self.coop_close_state = match current {
            InWaveCoopCloseState::Done => InWaveCoopCloseState::Done,
            InWaveCoopCloseState::Idle { next_tick, retries } => {
                if tick < next_tick || (in_flight == 0 && tick < next_tick + 24) {
                    InWaveCoopCloseState::Idle { next_tick, retries }
                } else {
                    let mut online_per_link: std::collections::BTreeMap<(usize, usize), usize> =
                        std::collections::BTreeMap::new();
                    let mut node_degree: std::collections::BTreeMap<usize, usize> =
                        std::collections::BTreeMap::new();
                    for &(s, r, ch, _) in &self.edges {
                        if driver.runtime.channel_online(s, r, &ch) {
                            let key = (s.min(r), s.max(r));
                            *online_per_link.entry(key).or_default() += 1;
                            *node_degree.entry(s).or_default() += 1;
                            *node_degree.entry(r).or_default() += 1;
                        }
                    }
                    let update_ch = match &self.update_state {
                        InWaveUpdateState::AwaitOverflow { channel, .. }
                        | InWaveUpdateState::AwaitDisable { channel, .. }
                        | InWaveUpdateState::AwaitEnable { channel, .. } => Some(*channel),
                        _ => None,
                    };
                    let fc_ch = self.force_close_channel();
                    let candidates: Vec<(usize, usize, Hash256, Hash256, bool)> = self
                        .edges
                        .iter()
                        .copied()
                        .filter_map(|(s, r, ch, ftx)| {
                            let key = (s.min(r), s.max(r));
                            let link_online = online_per_link.get(&key).copied().unwrap_or(0);
                            let safe_redundant = link_online >= 2
                                || (tick >= next_tick + 20
                                    && link_online >= 1
                                    && node_degree.get(&s).copied().unwrap_or(0) >= 2
                                    && node_degree.get(&r).copied().unwrap_or(0) >= 2);
                            if (tick < self.hot_ramp_ticks && self.hot_link == Some(key))
                                || !safe_redundant
                                || self.disabled_channels.contains(&(s, ch))
                                || update_ch == Some(ch)
                                || fc_ch == Some(ch)
                                || !driver.runtime.channel_online(s, r, &ch)
                                || !driver.runtime.node_available(s)
                                || !driver.runtime.node_available(r)
                            {
                                return None;
                            }
                            let has_tlc = [s, r].iter().any(|&n| {
                                driver
                                    .runtime
                                    .channel(n, &ch)
                                    .is_some_and(|st| st.any_tlc_pending())
                            });
                            Some((s, r, ch, ftx, has_tlc))
                        })
                        .collect();
                    let picked = candidates.iter().copied().find(|c| c.4).or_else(|| {
                        (in_flight == 0 && tick >= next_tick + 80)
                            .then(|| candidates.first().copied())
                            .flatten()
                    });
                    if let Some((s, r, ch, ftx, has_tlc)) = picked {
                        let (closer, peer) = if self.rng.random() { (s, r) } else { (r, s) };
                        let mutual = self.rng.random_bool(0.5);
                        if let Ok(rx) = driver.runtime.request(closer, |reply| {
                            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                                channel_id: ch,
                                command: ChannelCommand::Shutdown(
                                    fnn::fiber::channel::ShutdownCommand {
                                        close_script: None,
                                        fee_rate: None,
                                        force: false,
                                    },
                                    reply,
                                ),
                            })
                        }) {
                            if mutual {
                                let _ = driver.runtime.request(peer, |reply| {
                                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                                        channel_id: ch,
                                        command: ChannelCommand::Shutdown(
                                            fnn::fiber::channel::ShutdownCommand {
                                                close_script: None,
                                                fee_rate: None,
                                                force: false,
                                            },
                                            reply,
                                        ),
                                    })
                                });
                            }
                            driver.runtime.note(format_args!(
                                "in-wave mid-flight coop-close {}-{} channel={ch} has_tlc={has_tlc} mutual={mutual}",
                                NAMES[closer], NAMES[peer]
                            ));
                            InWaveCoopCloseState::AwaitShutdownReply {
                                channel: ch,
                                funding_tx: ftx,
                                has_tlc,
                                rx,
                                deadline_tick: tick + 40,
                                retries,
                            }
                        } else {
                            InWaveCoopCloseState::Idle {
                                next_tick: tick + 4,
                                retries,
                            }
                        }
                    } else {
                        InWaveCoopCloseState::Idle { next_tick, retries }
                    }
                }
            }
            InWaveCoopCloseState::AwaitShutdownReply {
                channel,
                funding_tx,
                has_tlc,
                mut rx,
                deadline_tick,
                retries,
            } => match rx.try_recv() {
                Ok(Ok(())) => InWaveCoopCloseState::AwaitConfirmed {
                    channel,
                    funding_tx,
                    has_tlc,
                    deadline_tick: tick + 260,
                },
                Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => {
                    if retries < 6 {
                        InWaveCoopCloseState::Idle {
                            next_tick: tick + 6,
                            retries: retries + 1,
                        }
                    } else {
                        InWaveCoopCloseState::Done
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) if tick > deadline_tick => {
                    if retries < 6 {
                        InWaveCoopCloseState::Idle {
                            next_tick: tick + 6,
                            retries: retries + 1,
                        }
                    } else {
                        InWaveCoopCloseState::Done
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) => {
                    InWaveCoopCloseState::AwaitShutdownReply {
                        channel,
                        funding_tx,
                        has_tlc,
                        rx,
                        deadline_tick,
                        retries,
                    }
                }
            },
            InWaveCoopCloseState::AwaitConfirmed {
                channel,
                funding_tx,
                has_tlc,
                deadline_tick,
            } => {
                if driver.runtime.chain.funding_spend(funding_tx).is_some() {
                    if has_tlc {
                        driver.coverage.hit("in_wave_coop_close_active_tlc");
                    }
                    InWaveCoopCloseState::Done
                } else if tick > deadline_tick {
                    InWaveCoopCloseState::ObserveConfirmed {
                        funding_tx,
                        has_tlc,
                    }
                } else {
                    InWaveCoopCloseState::AwaitConfirmed {
                        channel,
                        funding_tx,
                        has_tlc,
                        deadline_tick,
                    }
                }
            }
            InWaveCoopCloseState::ObserveConfirmed {
                funding_tx,
                has_tlc,
            } => {
                if driver.runtime.chain.funding_spend(funding_tx).is_some() {
                    if has_tlc {
                        driver.coverage.hit("in_wave_coop_close_active_tlc");
                    }
                    InWaveCoopCloseState::Done
                } else {
                    InWaveCoopCloseState::ObserveConfirmed {
                        funding_tx,
                        has_tlc,
                    }
                }
            }
        };
        Ok(())
    }

    fn advance_update_channel(
        &mut self,
        driver: &mut Driver,
        tick: usize,
        in_flight: usize,
    ) -> Result<()> {
        let current = std::mem::replace(&mut self.update_state, InWaveUpdateState::Done);
        self.update_state = match current {
            InWaveUpdateState::Done => InWaveUpdateState::Done,
            InWaveUpdateState::Idle { next_tick } => {
                if tick < next_tick || (in_flight == 0 && tick < next_tick + 25) {
                    InWaveUpdateState::Idle { next_tick }
                } else {
                    let fc_ch = self.force_close_channel();
                    let cc_ch = self.coop_close_channel();
                    let hot_link = (tick < self.hot_ramp_ticks)
                        .then_some(self.hot_link)
                        .flatten();
                    let online_edges: Vec<(usize, usize, Hash256)> = self
                        .edges
                        .iter()
                        .copied()
                        .filter_map(|(s, r, ch, _)| {
                            (fc_ch != Some(ch)
                                && cc_ch != Some(ch)
                                && hot_link != Some(super::swarm::random::link(s, r)))
                            .then_some((s, r, ch))
                        })
                        .filter(|&(sender, receiver, channel)| {
                            driver.runtime.channel_online(sender, receiver, &channel)
                                && !self.disabled_channels.contains(&(sender, channel))
                        })
                        .collect();
                    if online_edges.is_empty() {
                        InWaveUpdateState::Idle {
                            next_tick: tick + 5,
                        }
                    } else {
                        let (sender, receiver, channel) =
                            online_edges[self.rng.random_range(0..online_edges.len())];
                        let Some(ch) = driver.runtime.channel(sender, &channel) else {
                            self.update_state = InWaveUpdateState::Idle {
                                next_tick: tick + 5,
                            };
                            return Ok(());
                        };
                        let before_enabled = ch.local_tlc_info.enabled;
                        let before_fee = ch.local_tlc_info.tlc_fee_proportional_millionths;
                        match driver.runtime.request(sender, |reply| {
                            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                                channel_id: channel,
                                command: ChannelCommand::Update(
                                    UpdateCommand {
                                        enabled: Some(false),
                                        tlc_expiry_delta: None,
                                        tlc_minimum_value: None,
                                        tlc_fee_proportional_millionths: Some(
                                            u128::from(u64::MAX) + 1,
                                        ),
                                    },
                                    reply,
                                ),
                            })
                        }) {
                            Ok(rx) => {
                                if in_flight > 0 {
                                    self.in_flight_ops += 1;
                                }
                                driver.runtime.note(format_args!(
                                    "in-wave chaos UpdateChannel overflow probe {}->{} ch={} inflight={in_flight}",
                                    NAMES[sender], NAMES[receiver], channel
                                ));
                                InWaveUpdateState::AwaitOverflow {
                                    sender,
                                    receiver,
                                    channel,
                                    before_enabled,
                                    before_fee,
                                    rx,
                                    deadline_tick: tick + 30,
                                }
                            }
                            Err(_) => InWaveUpdateState::Idle {
                                next_tick: tick + 5,
                            },
                        }
                    }
                }
            }
            InWaveUpdateState::AwaitOverflow {
                sender,
                receiver,
                channel,
                before_enabled,
                before_fee,
                mut rx,
                deadline_tick,
            } => match rx.try_recv() {
                Ok(Ok(())) => {
                    driver
                        .coverage
                        .record_never_violation("never:failed_op_atomicity_violation");
                    bail!(
                        "in-wave Failed-Op Atomicity violated: UpdateChannel accepted tlc_fee_proportional_millionths > u64::MAX on {} ch={channel}",
                        NAMES[sender]
                    );
                }
                Ok(Err(_)) => {
                    if let Some(ch) = driver.runtime.channel(sender, &channel) {
                        if ch.local_tlc_info.enabled != before_enabled
                            || ch.local_tlc_info.tlc_fee_proportional_millionths != before_fee
                        {
                            driver
                                .coverage
                                .record_never_violation("never:failed_op_atomicity_violation");
                            bail!(
                                "in-wave Failed-Op Atomicity violated: rejected overflow UpdateChannel mutated policy on {} ch={channel} (enabled {} -> {}, fee {} -> {})",
                                NAMES[sender],
                                before_enabled,
                                ch.local_tlc_info.enabled,
                                before_fee,
                                ch.local_tlc_info.tlc_fee_proportional_millionths
                            );
                        }
                    }
                    driver
                        .coverage
                        .hit("in_wave_update_channel_fee_overflow_rejected");
                    match driver.runtime.request(sender, |reply| {
                        FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                            channel_id: channel,
                            command: ChannelCommand::Update(
                                UpdateCommand {
                                    enabled: Some(false),
                                    tlc_expiry_delta: None,
                                    tlc_minimum_value: None,
                                    tlc_fee_proportional_millionths: None,
                                },
                                reply,
                            ),
                        })
                    }) {
                        Ok(disable_rx) => {
                            self.disabled_channels.insert((sender, channel));
                            InWaveUpdateState::AwaitDisable {
                                sender,
                                receiver,
                                channel,
                                rx: disable_rx,
                                deadline_tick: tick + 30,
                            }
                        }
                        Err(_) => InWaveUpdateState::Idle {
                            next_tick: tick + 5,
                        },
                    }
                }
                Err(oneshot::error::TryRecvError::Closed) => InWaveUpdateState::Idle {
                    next_tick: tick + 5,
                },
                Err(oneshot::error::TryRecvError::Empty) if tick > deadline_tick => {
                    InWaveUpdateState::Idle {
                        next_tick: tick + 5,
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) => InWaveUpdateState::AwaitOverflow {
                    sender,
                    receiver,
                    channel,
                    before_enabled,
                    before_fee,
                    rx,
                    deadline_tick,
                },
            },
            InWaveUpdateState::AwaitDisable {
                sender,
                receiver,
                channel,
                mut rx,
                deadline_tick,
            } => match rx.try_recv() {
                Ok(Ok(())) => {
                    if let Some(ch) = driver.runtime.channel(sender, &channel) {
                        ensure!(
                            !ch.local_tlc_info.enabled,
                            "in-wave UpdateChannel: subsequent disable did not propagate on {} ch={channel}",
                            NAMES[sender]
                        );
                    }
                    let target_tlc_expiry_delta = if driver.chaos.is_some() {
                        MUTATED_TLC_EXPIRY_DELTA_MS
                    } else {
                        MUTATED_TLC_EXPIRY_DELTA_MS
                            .max(fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA - 60_000)
                    };
                    if driver.chaos.is_some() {
                        self.mutated_expiry_channels.insert((sender, channel));
                    }
                    match driver.runtime.request(sender, |reply| {
                        FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                            channel_id: channel,
                            command: ChannelCommand::Update(
                                UpdateCommand {
                                    enabled: Some(true),
                                    tlc_expiry_delta: Some(target_tlc_expiry_delta),
                                    tlc_minimum_value: Some(MUTATED_TLC_MIN_VALUE),
                                    tlc_fee_proportional_millionths: Some(MUTATED_RELAY_FEE_PPM),
                                },
                                reply,
                            ),
                        })
                    }) {
                        Ok(enable_rx) => InWaveUpdateState::AwaitEnable {
                            sender,
                            receiver,
                            channel,
                            rx: enable_rx,
                            deadline_tick: tick + 30,
                        },
                        Err(_) => InWaveUpdateState::Idle {
                            next_tick: tick + 5,
                        },
                    }
                }
                Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => InWaveUpdateState::Idle {
                    next_tick: tick + 5,
                },
                Err(oneshot::error::TryRecvError::Empty) if tick > deadline_tick => {
                    InWaveUpdateState::Idle {
                        next_tick: tick + 5,
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) => InWaveUpdateState::AwaitDisable {
                    sender,
                    receiver,
                    channel,
                    rx,
                    deadline_tick,
                },
            },
            InWaveUpdateState::AwaitEnable {
                sender,
                receiver,
                channel,
                mut rx,
                deadline_tick,
            } => match rx.try_recv() {
                Ok(Ok(())) => {
                    self.disabled_channels.remove(&(sender, channel));
                    if driver.chaos.is_some() {
                        self.mutated_expiry_channels.insert((sender, channel));
                    }
                    if let Some(ch) = driver.runtime.channel(sender, &channel) {
                        ensure!(
                            ch.local_tlc_info.enabled,
                            "in-wave UpdateChannel: subsequent re-enable did not propagate on {} ch={channel}",
                            NAMES[sender]
                        );
                        let expected_tlc_expiry_delta = if driver.chaos.is_some() {
                            MUTATED_TLC_EXPIRY_DELTA_MS
                        } else {
                            MUTATED_TLC_EXPIRY_DELTA_MS
                                .max(fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA - 60_000)
                        };
                        ensure!(
                            ch.local_tlc_info.tlc_fee_proportional_millionths
                                == MUTATED_RELAY_FEE_PPM
                                && ch.local_tlc_info.tlc_expiry_delta == expected_tlc_expiry_delta
                                && ch.local_tlc_info.tlc_minimum_value == MUTATED_TLC_MIN_VALUE,
                            "in-wave UpdateChannel: numeric policy mutation did not propagate on {} ch={channel} (fee={}, expiry={}, min={})",
                            NAMES[sender],
                            ch.local_tlc_info.tlc_fee_proportional_millionths,
                            ch.local_tlc_info.tlc_expiry_delta,
                            ch.local_tlc_info.tlc_minimum_value,
                        );
                    }
                    driver
                        .coverage
                        .hit("in_wave_update_channel_disable_enable_propagated");
                    driver.coverage.hit("in_wave_update_channel_numeric_policy");
                    driver.runtime.note(format_args!(
                        "in-wave chaos UpdateChannel passed {}->{} ch={channel}",
                        NAMES[sender], NAMES[receiver]
                    ));
                    self.update_cycles_done = self.update_cycles_done.saturating_add(1);
                    if self.update_cycles_done < 3 {
                        InWaveUpdateState::Idle {
                            next_tick: tick + 20,
                        }
                    } else {
                        InWaveUpdateState::Done
                    }
                }
                Ok(Err(_)) | Err(oneshot::error::TryRecvError::Closed) => InWaveUpdateState::Idle {
                    next_tick: tick + 5,
                },
                Err(oneshot::error::TryRecvError::Empty) if tick > deadline_tick => {
                    InWaveUpdateState::Idle {
                        next_tick: tick + 5,
                    }
                }
                Err(oneshot::error::TryRecvError::Empty) => InWaveUpdateState::AwaitEnable {
                    sender,
                    receiver,
                    channel,
                    rx,
                    deadline_tick,
                },
            },
        };
        Ok(())
    }

    fn advance_pending_offer(
        &mut self,
        driver: &mut Driver,
        tick: usize,
        in_flight: usize,
    ) -> Result<()> {
        let current = std::mem::replace(&mut self.offer_state, InWaveOfferState::Done);
        self.offer_state = match current {
            InWaveOfferState::Done => InWaveOfferState::Done,
            InWaveOfferState::Idle { next_tick } => {
                if tick < next_tick || (in_flight == 0 && tick < next_tick + 25) {
                    InWaveOfferState::Idle { next_tick }
                } else {
                    let node_count = driver.runtime.peers.len();
                    let mut chosen_pair = None;
                    for to in 0..node_count {
                        if !driver.runtime.node_available(to) {
                            continue;
                        }
                        for from in 0..node_count {
                            if from != to
                                && driver.runtime.node_available(from)
                                && driver.runtime.link(from, to)
                            {
                                chosen_pair = Some((from, to));
                                break;
                            }
                        }
                        if chosen_pair.is_some() {
                            break;
                        }
                    }
                    let template_ch = self.edges.iter().find_map(|&(sender, _, channel, _)| {
                        driver.runtime.channel(sender, &channel)
                    });
                    let Some(((from, to), ch_state)) = chosen_pair.zip(template_ch) else {
                        self.offer_state = InWaveOfferState::Idle {
                            next_tick: tick + 5,
                        };
                        return Ok(());
                    };
                    let Some(valid_nonce) = ch_state
                        .session
                        .remote_nonce
                        .clone()
                        .or_else(|| ch_state.session.bootstrap_remote_nonce.clone())
                    else {
                        self.offer_state = InWaveOfferState::Idle {
                            next_tick: tick + 5,
                        };
                        return Ok(());
                    };
                    let mut valid_id_bytes = [0u8; 32];
                    let mut invalid_id_bytes = [0u8; 32];
                    self.rng.fill(&mut valid_id_bytes);
                    self.rng.fill(&mut invalid_id_bytes);
                    valid_id_bytes[0] = 0xE1;
                    invalid_id_bytes[0] = 0xE2;
                    let valid_offer_id = Hash256::from(valid_id_bytes);
                    let invalid_offer_id = Hash256::from(invalid_id_bytes);
                    let commitment_delay_epoch =
                        EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1)
                            .full_value();
                    let base_open = OpenChannelV2 {
                        chain_hash: get_chain_hash(),
                        channel_id: valid_offer_id,
                        funding_udt_type_script: None,
                        funding_amount: FUNDING_AMOUNT,
                        shutdown_script: ch_state.get_local_shutdown_script(),
                        reserved_ckb_amount: ch_state.local_reserved_ckb_amount,
                        funding_fee_rate: DEFAULT_FEE_RATE,
                        commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
                        commitment_delay_epoch,
                        max_tlc_value_in_flight: FUNDING_AMOUNT,
                        max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
                        funding_pubkey: Privkey::from([0x65; 32]).pubkey(),
                        tlc_basepoint: Privkey::from([0x66; 32]).pubkey(),
                        first_per_commitment_point: Privkey::from([0x67; 32]).pubkey(),
                        second_per_commitment_point: Privkey::from([0x68; 32]).pubkey(),
                        channel_announcement_nonce: None,
                        initial_commitment_nonce: valid_nonce,
                        channel_flags: ChannelFlags::empty(),
                        channel_features: 1,
                    };
                    let sent_before = driver.runtime.links[&(from, to)].injected_sent();
                    let guard = Fault::FloodWire {
                        from,
                        to,
                        actions: vec![InjectedWireAction::SendFrame(
                            FiberMessage::open_channel_v2(base_open.clone()),
                        )],
                        allow_malformed_disconnect: false,
                    }
                    .inject(&mut driver.runtime)?;
                    if in_flight > 0 {
                        self.in_flight_ops += 1;
                    }
                    driver.runtime.note(format_args!(
                        "in-wave chaos pending-offer probe {}->{} valid={} inflight={in_flight}",
                        NAMES[from], NAMES[to], valid_offer_id
                    ));
                    InWaveOfferState::AwaitValidInject {
                        from,
                        to,
                        valid_offer_id,
                        invalid_offer_id,
                        base_open: Box::new(base_open),
                        sent_before,
                        guard: Some(guard),
                        deadline_tick: tick + 25,
                    }
                }
            }
            InWaveOfferState::AwaitValidInject {
                from,
                to,
                valid_offer_id,
                invalid_offer_id,
                base_open,
                sent_before,
                mut guard,
                deadline_tick,
            } => {
                if driver.runtime.links[&(from, to)].injected_sent() > sent_before {
                    if let Some(g) = guard.take() {
                        g.heal(&mut driver.runtime);
                    }
                    InWaveOfferState::AwaitValidAdmitted {
                        from,
                        to,
                        valid_offer_id,
                        invalid_offer_id,
                        base_open,
                        deadline_tick: tick + 20,
                    }
                } else if tick > deadline_tick || !driver.runtime.node_available(to) {
                    if let Some(g) = guard.take() {
                        g.heal(&mut driver.runtime);
                    }
                    InWaveOfferState::Idle {
                        next_tick: tick + 5,
                    }
                } else {
                    InWaveOfferState::AwaitValidInject {
                        from,
                        to,
                        valid_offer_id,
                        invalid_offer_id,
                        base_open,
                        sent_before,
                        guard,
                        deadline_tick,
                    }
                }
            }
            InWaveOfferState::AwaitValidAdmitted {
                from,
                to,
                valid_offer_id,
                invalid_offer_id,
                base_open,
                deadline_tick,
            } => {
                if !driver.runtime.node_available(to) || tick > deadline_tick {
                    InWaveOfferState::Idle {
                        next_tick: tick + 5,
                    }
                } else if driver.runtime.nodes.borrow()[to]
                    .pending_channels
                    .contains(&valid_offer_id)
                {
                    let oversized_script = base_open
                        .shutdown_script
                        .clone()
                        .as_builder()
                        .args(vec![0xAAu8; 52_000].pack())
                        .build();
                    let invalid_open = OpenChannelV2 {
                        channel_id: invalid_offer_id,
                        shutdown_script: oversized_script,
                        reserved_ckb_amount: 6_000_000_000_000,
                        funding_amount: 7_000_000_000_000,
                        max_tlc_value_in_flight: 7_000_000_000_000,
                        ..(*base_open).clone()
                    };
                    let to_generation = driver.runtime.nodes.borrow()[to].generation;
                    let sent_before = driver.runtime.links[&(from, to)].injected_sent();
                    let guard = Fault::FloodWire {
                        from,
                        to,
                        actions: vec![InjectedWireAction::SendFrame(
                            FiberMessage::open_channel_v2(invalid_open),
                        )],
                        allow_malformed_disconnect: false,
                    }
                    .inject(&mut driver.runtime)?;
                    InWaveOfferState::AwaitInvalidInject {
                        from,
                        to,
                        to_generation,
                        valid_offer_id,
                        invalid_offer_id,
                        sent_before,
                        guard: Some(guard),
                        deadline_tick: tick + 25,
                    }
                } else {
                    InWaveOfferState::AwaitValidAdmitted {
                        from,
                        to,
                        valid_offer_id,
                        invalid_offer_id,
                        base_open,
                        deadline_tick,
                    }
                }
            }
            InWaveOfferState::AwaitInvalidInject {
                from,
                to,
                to_generation,
                valid_offer_id,
                invalid_offer_id,
                sent_before,
                mut guard,
                deadline_tick,
            } => {
                let to_still_same_session = driver.runtime.node_available(to)
                    && driver.runtime.nodes.borrow()[to].generation == to_generation
                    && driver.runtime.link(from, to);
                if !to_still_same_session || tick > deadline_tick {
                    if let Some(g) = guard.take() {
                        g.heal(&mut driver.runtime);
                    }
                    InWaveOfferState::Idle {
                        next_tick: tick + 5,
                    }
                } else if driver.runtime.links[&(from, to)].injected_sent() > sent_before {
                    if let Some(g) = guard.take() {
                        g.heal(&mut driver.runtime);
                    }
                    InWaveOfferState::AwaitInvalidChecked {
                        from,
                        to,
                        to_generation,
                        valid_offer_id,
                        invalid_offer_id,
                        check_tick: tick + 6,
                    }
                } else {
                    InWaveOfferState::AwaitInvalidInject {
                        from,
                        to,
                        to_generation,
                        valid_offer_id,
                        invalid_offer_id,
                        sent_before,
                        guard,
                        deadline_tick,
                    }
                }
            }
            InWaveOfferState::AwaitInvalidChecked {
                from,
                to,
                to_generation,
                valid_offer_id,
                invalid_offer_id,
                check_tick,
            } => {
                let to_still_same_session = driver.runtime.node_available(to)
                    && driver.runtime.nodes.borrow()[to].generation == to_generation
                    && driver.runtime.link(from, to);
                if !to_still_same_session {
                    InWaveOfferState::Idle {
                        next_tick: tick + 5,
                    }
                } else if tick < check_tick {
                    InWaveOfferState::AwaitInvalidChecked {
                        from,
                        to,
                        to_generation,
                        valid_offer_id,
                        invalid_offer_id,
                        check_tick,
                    }
                } else {
                    let nodes = driver.runtime.nodes.borrow();
                    if nodes[to].pending_channels.contains(&invalid_offer_id) {
                        driver
                            .coverage
                            .record_never_violation("never:failed_op_atomicity_violation");
                        bail!(
                            "in-wave Failed-Op Atomicity violated: oversized offer {invalid_offer_id} was unexpectedly admitted on {}",
                            NAMES[to]
                        );
                    }
                    if !nodes[to].pending_channels.contains(&valid_offer_id) {
                        if nodes[to].expired_pending_offers.contains(&valid_offer_id) {
                            drop(nodes);
                            self.offer_state = InWaveOfferState::Idle {
                                next_tick: tick + 5,
                            };
                            return Ok(());
                        }
                        driver
                            .coverage
                            .record_never_violation("never:failed_op_atomicity_violation");
                        bail!(
                            "in-wave Failed-Op Atomicity violated: rejected oversized offer {invalid_offer_id} dropped existing pending offer {valid_offer_id} on {}",
                            NAMES[to]
                        );
                    }
                    drop(nodes);
                    driver
                        .coverage
                        .hit("in_wave_pending_offer_rejected_preserves_existing");
                    driver.runtime.note(format_args!(
                        "in-wave chaos pending-offer passed on {} valid={valid_offer_id} rejected={invalid_offer_id}",
                        NAMES[to]
                    ));
                    InWaveOfferState::Done
                }
            }
        };
        Ok(())
    }

    fn finish(&mut self, driver: &mut Driver) -> Result<()> {
        match std::mem::replace(&mut self.force_close_state, InWaveForceCloseState::Done) {
            InWaveForceCloseState::AwaitShutdownReply {
                funding_tx,
                compound_fault,
                ..
            }
            | InWaveForceCloseState::AwaitCommitmentConfirmed {
                funding_tx,
                compound_fault,
                ..
            } => {
                let confirmed = driver.runtime.chain.funding_spend(funding_tx).is_some();
                if let Some(cf) = compound_fault {
                    if confirmed {
                        driver
                            .coverage
                            .hit("in_wave_force_close_eclipse_opposing_skew");
                    }
                    cf.heal(driver);
                }
                if confirmed {
                    driver.coverage.hit("in_wave_force_close");
                }
            }
            InWaveForceCloseState::ReorgHold {
                closer,
                peer,
                commitment,
                funding_tx,
                compound_fault,
                ..
            } => {
                if driver.runtime.chain.funding_spend(funding_tx).is_none() {
                    driver.advance_clock_by(10_000);
                    let _ = driver.runtime.chain.propose_staged_tx(commitment);
                    let _ = driver.runtime.chain.commit_staged_tx(commitment);
                    let _ = driver.scan_onchain([closer, peer]);
                }
                if let Some(cf) = compound_fault {
                    cf.heal(driver);
                }
                driver.coverage.hit("in_wave_force_close");
            }
            InWaveForceCloseState::Idle { .. } | InWaveForceCloseState::Done => {}
        }
        if let InWaveCoopCloseState::AwaitShutdownReply {
            funding_tx,
            has_tlc,
            ..
        }
        | InWaveCoopCloseState::AwaitConfirmed {
            funding_tx,
            has_tlc,
            ..
        }
        | InWaveCoopCloseState::ObserveConfirmed {
            funding_tx,
            has_tlc,
        } = std::mem::replace(&mut self.coop_close_state, InWaveCoopCloseState::Done)
        {
            if has_tlc && driver.runtime.chain.funding_spend(funding_tx).is_some() {
                driver.coverage.hit("in_wave_coop_close_active_tlc");
            }
        }
        if let InWaveConflictRpcState::AwaitReplies {
            node,
            hash,
            mut settle_rx,
            mut cancel_rx,
            mut settle_ok,
            mut cancel_ok,
            ..
        } = std::mem::replace(&mut self.conflict_rpc_state, InWaveConflictRpcState::Done)
        {
            if let Some(rx) = settle_rx.as_mut() {
                if let Ok(Ok(())) = rx.try_recv() {
                    settle_ok = Some(true);
                }
            }
            if let Some(rx) = cancel_rx.as_mut() {
                if let Ok(Ok(())) = rx.try_recv() {
                    cancel_ok = Some(true);
                }
            }
            if settle_ok == Some(true) && cancel_ok == Some(true) {
                driver
                    .coverage
                    .record_never_violation("never:double_settlement");
                bail!(
                    "in-wave conflicting RPC double-settlement on {} hash={hash}: SettleInvoice and CancelInvoice BOTH succeeded",
                    NAMES[node]
                );
            }
        }
        if self.clock_skew_applied {
            driver.clear_node_clock_skews();
            self.clock_skew_applied = false;
        }
        // Heal any lingering wire-injection guard if the wave drained early.
        match std::mem::replace(&mut self.offer_state, InWaveOfferState::Done) {
            InWaveOfferState::AwaitValidInject { mut guard, .. }
            | InWaveOfferState::AwaitInvalidInject { mut guard, .. } => {
                if let Some(g) = guard.take() {
                    g.heal(&mut driver.runtime);
                }
            }
            _ => {}
        }
        // Re-enable any channel that was temporarily disabled by the in-wave UpdateChannel probe
        // if a concurrent crash prevented the in-wave re-enable from completing.
        let disabled: Vec<(usize, Hash256)> = self.disabled_channels.iter().copied().collect();
        for (sender, channel) in disabled {
            if let Some(ch) = driver.runtime.channel(sender, &channel) {
                if ch.is_ready() && !ch.local_tlc_info.enabled {
                    if let Ok(reply) = driver.runtime.request(sender, |reply| {
                        FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                            channel_id: channel,
                            command: ChannelCommand::Update(
                                UpdateCommand {
                                    enabled: Some(true),
                                    tlc_expiry_delta: None,
                                    tlc_minimum_value: None,
                                    tlc_fee_proportional_millionths: None,
                                },
                                reply,
                            ),
                        })
                    }) {
                        let _ = driver.reply("in-wave cleanup re-enable channel", reply);
                    }
                }
            }
        }
        self.disabled_channels.clear();
        // Restore any channel whose `tlc_expiry_delta` was lowered below the heterogeneous
        // `commitment_delay_epoch` ceiling during a chaos wave so subsequent healthy recovery
        // waves (`must_succeed = true`) are not rejected with `IncorrectTlcExpiry`.
        let restore_delta = fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA - 60_000;
        let mutated_expiry: Vec<(usize, Hash256)> =
            self.mutated_expiry_channels.iter().copied().collect();
        for (sender, channel) in mutated_expiry {
            if let Some(ch) = driver.runtime.channel(sender, &channel) {
                if ch.is_ready() && ch.local_tlc_info.tlc_expiry_delta < restore_delta {
                    if let Ok(reply) = driver.runtime.request(sender, |reply| {
                        FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                            channel_id: channel,
                            command: ChannelCommand::Update(
                                UpdateCommand {
                                    enabled: Some(true),
                                    tlc_expiry_delta: Some(restore_delta),
                                    tlc_minimum_value: None,
                                    tlc_fee_proportional_millionths: None,
                                },
                                reply,
                            ),
                        })
                    }) {
                        let _ = driver.reply("in-wave cleanup restore tlc_expiry_delta", reply);
                    }
                }
            }
        }
        self.mutated_expiry_channels.clear();
        if self.in_flight_ops > 0 {
            driver.coverage.hit("in_wave_concurrent_chaos_overlapped");
        }
        Ok(())
    }
}

impl Driver {
    pub(super) fn swarm(&mut self, seed: u64, links: &[(usize, usize)]) -> Result<()> {
        let edges = links
            .iter()
            .map(|&(from, to)| self.public_edge(from, to, FUNDING_AMOUNT, RELAY_FEE_PPM))
            .collect::<Result<Vec<_>>>()?;
        self.step()?;
        simulation::observe_tlc_settlements();
        let mut ledger = Ledger::new(&edges);
        let mut workload = StdRng::seed_from_u64(seed ^ 0x0073_776f_726b);
        let mut faults = StdRng::seed_from_u64(seed ^ 0x0073_6661_756c);
        let mut invoices = StdRng::seed_from_u64(seed ^ 0x0073_696e_766f);

        let baseline = [
            order(0, 0, Kind::Mpp, MPP_AMOUNT),
            order(0, 3, Kind::Mpp, MPP_AMOUNT),
            order(0, 1, Kind::Multihop, 100_000),
            order(0, 2, Kind::Multihop, 100_000),
        ];
        let mut payments = self.prepare_payments(baseline, &mut invoices, &mut ledger)?;
        let baseline = self.drive_payment_wave("baseline", &mut payments, &mut [], &mut ledger)?;
        ensure!(
            baseline.peak >= 2,
            "baseline never had concurrent payments in flight"
        );
        ledger.check_payments(self, &payments, true)?;

        let mut stress = vec![
            order(0, 0, Kind::Mpp, MPP_AMOUNT),
            order(0, 3, Kind::Mpp, MPP_AMOUNT),
            order(0, 1, Kind::Multihop, 100_000),
            order(0, 2, Kind::Multihop, 100_000),
        ];
        for tick in 1..=6 {
            let from = workload.random_range(0..self.runtime.peers.len());
            let kind = [Kind::Direct, Kind::Multihop, Kind::Mpp][workload.random_range(0..3)];
            let amount = if kind == Kind::Mpp {
                MPP_AMOUNT
            } else {
                workload.random_range(100_000..1_000_000)
            };
            stress.push(order(
                workload.random_range(tick * 2..=tick * 2 + 1),
                from,
                kind,
                amount,
            ));
        }
        let mut stress = self.prepare_payments(stress, &mut invoices, &mut ledger)?;
        let mut windows = schedule_fault_windows(&mut faults, links, self.runtime.peers.len(), 100);
        let wave =
            self.drive_payment_wave("fault workload", &mut stress, &mut windows, &mut ledger)?;
        ensure!(
            wave.fault_overlapped_payment,
            "no scheduled fault overlapped an in-flight payment"
        );
        ledger.check_payments(self, &stress, false)?;

        // Advance past PaymentHistory's 60s DEFAULT_MIN_FAIL_RELAX_INTERVAL so routes
        // penalized during the fault wave are eligible again for healthy recovery probes.
        self.advance_clock_by(61_000);
        let probes = [
            order(0, 0, Kind::Direct, 10_000),
            order(0, 3, Kind::Direct, 10_000),
            order(0, 1, Kind::Multihop, 10_000),
            order(0, 2, Kind::Multihop, 10_000),
        ];
        let mut probes = self.prepare_payments(probes, &mut invoices, &mut ledger)?;
        self.drive_payment_wave("recovery probes", &mut probes, &mut [], &mut ledger)?;
        ledger.check_payments(self, &probes, true)?;
        ledger.check_consumed()?;
        self.runtime
            .note("swarm reconciled all payments, TLC fulfillments and channels");
        Ok(())
    }

    fn prepare_payments(
        &mut self,
        orders: impl IntoIterator<Item = Order>,
        invoices: &mut impl Rng,
        ledger: &mut Ledger,
    ) -> Result<Vec<Payment>> {
        let mut payments = Vec::new();
        for order in orders {
            if self.chaos.is_some() && !self.runtime.node_available(order.to) {
                self.until("payee online while preparing workload", |s| {
                    Ok(s.runtime.node_available(order.to).then_some(()))
                })?;
            }
            payments.push(self.prepare_payment_unchecked(order, invoices, ledger)?);
        }
        Ok(payments)
    }

    fn prepare_payment_unchecked(
        &mut self,
        order: Order,
        invoices: &mut impl Rng,
        ledger: &mut Ledger,
    ) -> Result<Payment> {
        let preimage = Hash256::from(invoices.random::<[u8; 32]>());
        let key = Privkey::from([(order.to + 1) as u8; 32]);
        let is_manual_hold = order.hold.is_some();
        if order.amountless {
            self.coverage.hit("chaos_wave_amountless_invoice");
            if order.kind == Kind::Mpp {
                self.coverage.hit("chaos_wave_amountless_mpp_invoice");
            }
        }
        let mut builder = InvoiceBuilder::new(Currency::Fibd)
            .amount((!order.amountless).then_some(order.amount))
            .payment_secret(Hash256::from(invoices.random::<[u8; 32]>()))
            .payee_pub_key(self.runtime.peers[order.to].into())
            .allow_mpp(order.kind == Kind::Mpp);
        builder = if is_manual_hold {
            let payment_hash: Hash256 = order.hash_algorithm.hash(preimage).into();
            builder.payment_hash(payment_hash)
        } else {
            builder.payment_preimage(preimage)
        }
        .hash_algorithm(order.hash_algorithm);
        if order.hash_algorithm == HashAlgorithm::Sha256 {
            self.coverage.hit("swarm_variant_sha256");
        }
        let invoice =
            builder.build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &key.0))?;
        let hash = *invoice.payment_hash();
        self.runtime.nodes.borrow()[order.to]
            .node
            .as_ref()
            .context("payee offline while preparing workload")?
            .store
            .insert_invoice(invoice.clone(), (!is_manual_hold).then_some(preimage))?;
        ledger.register(hash, order.from, order.to, order.amount)?;
        Ok(Payment {
            order,
            hash,
            preimage: is_manual_hold.then_some(preimage),
            invoice: invoice.to_string(),
            admission: Admission::Scheduled,
            hold_state: if is_manual_hold {
                HoldState::WaitingReceived
            } else {
                HoldState::None
            },
            hold_reply: None,
        })
    }

    fn dispatch_hold_action(&mut self, payment: &mut Payment, action: HoldAction) -> Result<()> {
        let node = payment.order.to;
        if let Some(chaos) = self.chaos.as_mut() {
            chaos.before_hold_removal(
                &mut self.runtime,
                &self.coverage,
                node,
                payment.hash,
                action,
            )?;
        }
        let reply = match action {
            HoldAction::Settle => {
                let preimage = payment.preimage.context("manual hold preimage missing")?;
                self.runtime
                    .request(node, |reply| {
                        FiberActorCommand::SettleInvoice(payment.hash, preimage, reply)
                    })
                    .map(HoldReply::Settle)
            }
            HoldAction::Cancel => self
                .runtime
                .request(node, |reply| {
                    FiberActorCommand::CancelInvoice(payment.hash, reply)
                })
                .map(HoldReply::Cancel),
            HoldAction::Expire => unreachable!("hold expiry has no RPC"),
        };
        match reply {
            Ok(reply) => payment.hold_reply = Some(reply),
            Err(error) => {
                self.coverage.hit("chaos_wave_hold_request_error");
                self.runtime.note(format_args!(
                    "swarm hold {action:?} request failed node={} hash={}: {error}",
                    NAMES[node], payment.hash
                ));
            }
        }
        Ok(())
    }

    fn observe_hold_reply(&self, payment: &mut Payment) {
        let Some(reply) = payment.hold_reply.as_mut() else {
            return;
        };
        match reply.try_recv() {
            Ok(Ok(())) => {
                self.coverage.hit("chaos_wave_hold_reply_ok");
                payment.hold_state = HoldState::Acknowledged;
            }
            Ok(Err(error)) => {
                self.coverage.hit("chaos_wave_hold_reply_error");
                let status = self
                    .runtime
                    .store(payment.order.to)
                    .ok()
                    .and_then(|store| store.get_invoice_status(&payment.hash));
                self.runtime.note(format_args!(
                    "swarm hold {:?} reply error node={} hash={} submitted_status=Received current_status={status:?}: {error}",
                    payment.order.hold.map(|hold| hold.action), NAMES[payment.order.to], payment.hash
                ));
            }
            Err(oneshot::error::TryRecvError::Closed) => {
                self.coverage.hit("chaos_wave_hold_reply_lost");
            }
            Err(oneshot::error::TryRecvError::Empty) => return,
        }
        payment.hold_reply = None;
    }

    fn drive_payment_wave(
        &mut self,
        phase: &str,
        payments: &mut [Payment],
        faults: &mut [FaultWindow],
        ledger: &mut Ledger,
    ) -> Result<WaveResult> {
        self.drive_payment_wave_with_chaos(phase, payments, faults, ledger, None)
    }

    fn drive_payment_wave_with_chaos(
        &mut self,
        phase: &str,
        payments: &mut [Payment],
        faults: &mut [FaultWindow],
        ledger: &mut Ledger,
        mut in_wave_chaos: Option<&mut InWaveChaosScheduler>,
    ) -> Result<WaveResult> {
        self.runtime.note(format_args!("swarm {phase} starts"));
        let last_fault = faults
            .iter()
            .map(|window| window.end)
            .max()
            .unwrap_or_default();
        // A partial MPP or expiring manual hold may legitimately hold funds until the
        // protocol timer expires, even in a wave with zero injected fault windows.
        let has_mpp = payments.iter().any(|p| p.order.kind == Kind::Mpp);
        let has_hold = payments.iter().any(|p| p.order.hold.is_some());
        let budget = TICK * PHASE_TICKS as u32
            + if faults.is_empty() && self.chaos.is_none() && !has_mpp && !has_hold {
                Duration::ZERO
            } else {
                Duration::from_millis(DEFAULT_HOLD_TLC_TIMEOUT)
            };
        let last_order = payments
            .iter()
            .map(|p| p.order.tick)
            .max()
            .unwrap_or_default();
        let mut max_ticks = last_order + (budget.as_millis() / TICK.as_millis()) as usize;
        let hard_max_ticks = last_order + (MAX_ONCHAIN_DRAIN_MS / TICK.as_millis()) as usize;
        let mut last_onchain_state = (0usize, usize::MAX, false);
        let mut nudged_final_delay = false;
        let mut peak = 0;
        let mut hot_edge_saturated = false;
        let mut bidir_hot_saturated = false;
        let mut mpp_burst_observed = false;
        let mut multishard_mpp_observed = false;
        let mut dry_run_dispatched = false;
        let mut build_router_succeeded = false;
        let mut build_router_in_flight = false;
        let mut cached_onchain_sig = (0usize, 0usize, false);
        let mut faults_during_payment = false;
        let mut max_concurrent_faults = 0usize;
        let mut completed = vec![false; payments.len()];
        let mut active_indices: Vec<usize> = (0..payments.len()).collect();
        let mut cached_active = vec![false; payments.len()];
        let mut cached_relays: Vec<Vec<usize>> = vec![Vec::new(); payments.len()];
        let mut last_hold_poll_ver: Vec<Option<(u64, u64, u64, bool)>> = vec![None; payments.len()];
        let mut last_session_poll_ver: Vec<Option<(u64, u64, u64, bool)>> =
            vec![None; payments.len()];
        let mut prev_pending = payments.len();
        let mut concurrent_dry_runs: Vec<oneshot::Receiver<Result<SendPaymentResponse, String>>> =
            Vec::new();
        let mut concurrent_dry_run_hashes: BTreeSet<Hash256> = BTreeSet::new();
        let mut tick = 0;
        let mut quiet_ticks = 0usize;
        let mut last_progress_sig = (0usize, 0usize, 0usize, 0usize, (0usize, usize::MAX, false));
        const QUIET_FAST_FORWARD_TICKS: usize = 400;
        while tick < max_ticks {
            for window in faults.iter_mut() {
                window.advance(tick, &mut self.runtime, &self.coverage)?;
            }
            let peer_count = self.runtime.peers.len();
            let pre_step_disk_ver: Vec<(u64, u64, u64, bool)> = (0..peer_count)
                .map(|n| {
                    let disk = &self.runtime.disks[n];
                    (
                        disk.write_ops(),
                        disk.batch_commits(),
                        disk.power_loss_count(),
                        self.runtime.node_available(n),
                    )
                })
                .collect();
            let pre_step_stores: Vec<Option<fnn::store::Store>> = (0..peer_count)
                .map(|n| {
                    pre_step_disk_ver[n]
                        .3
                        .then(|| self.runtime.store(n).ok())
                        .flatten()
                })
                .collect();
            let payments_len = payments.len();
            for &idx in &active_indices {
                if completed[idx] {
                    continue;
                }
                let payment = &mut payments[idx];
                if matches!(payment.admission, Admission::Scheduled) && tick < payment.order.tick {
                    continue;
                }
                let order = &payment.order;
                if matches!(payment.admission, Admission::Scheduled)
                    && tick >= order.tick
                    && self.runtime.node_available(order.from)
                {
                    let max_parts = if order.kind == Kind::Mpp {
                        2 + u64::from(payment.hash.as_ref()[0] % 3)
                    } else {
                        1
                    };
                    let custom_records = order.with_custom_records.then(|| {
                        let mut data = std::collections::HashMap::new();
                        data.insert(0u32, vec![0x42u8, 0x24u8]);
                        fnn::fiber_types::PaymentCustomRecords { data }
                    });
                    if custom_records.is_some() {
                        self.coverage.hit("swarm_variant_custom_records");
                    }
                    if order.tlc_expiry_limit.is_some() || order.timeout.is_some() {
                        self.coverage.hit("swarm_variant_expiry_timeout");
                    }
                    // Fire a live `dry_run: true` SendPayment RPC FIRST (guaranteed on the first
                    // eligible order plus ~10% sampling thereafter) and wait across ticks for its
                    // reply before submitting the real payment.
                    if let Some(pinned_outpoint) = order.pinned_channel_outpoint.clone() {
                        if let Ok(router_rx) = self.runtime.request(order.from, |reply| {
                            FiberActorCommand::BuildPaymentRouter(
                                fnn::fiber::network::BuildRouterCommand {
                                    amount: Some(order.amount),
                                    udt_type_script: None,
                                    hops_info: vec![fnn::fiber::network::HopRequire {
                                        pubkey: self.runtime.peers[order.to],
                                        channel_outpoint: Some(pinned_outpoint),
                                    }],
                                    final_tlc_expiry_delta: None,
                                },
                                reply,
                            )
                        }) {
                            payment.admission = Admission::BuildRouterPending {
                                rx: router_rx,
                                max_parts,
                                custom_records,
                            };
                            continue;
                        }
                    } else if order.max_fee_amount.is_none()
                        && (!dry_run_dispatched || payment.hash.as_ref()[1].is_multiple_of(10))
                    {
                        if let Ok(dry_rx) = self.runtime.request(order.from, |reply| {
                            FiberActorCommand::SendPayment(
                                SendPaymentCommand {
                                    invoice: Some(payment.invoice.clone()),
                                    amount: order.amountless.then_some(order.amount),
                                    max_parts: Some(max_parts),
                                    max_fee_rate: Some(5),
                                    dry_run: true,
                                    ..Default::default()
                                },
                                reply,
                            )
                        }) {
                            dry_run_dispatched = true;
                            payment.admission = Admission::DryRunPending {
                                rx: dry_rx,
                                max_parts,
                                custom_records,
                            };
                            continue;
                        }
                    } else if order.kind == Kind::Direct
                        && !order.amountless
                        && order.max_fee_amount.is_none()
                        && order.tlc_expiry_limit.is_none()
                        && order.timeout.is_none()
                        && ((!build_router_succeeded && !build_router_in_flight)
                            || payment.hash.as_ref()[1] % 10 == 3)
                    {
                        if let Ok(router_rx) = self.runtime.request(order.from, |reply| {
                            FiberActorCommand::BuildPaymentRouter(
                                fnn::fiber::network::BuildRouterCommand {
                                    amount: Some(order.amount),
                                    udt_type_script: None,
                                    hops_info: vec![fnn::fiber::network::HopRequire {
                                        pubkey: self.runtime.peers[order.to],
                                        channel_outpoint: None,
                                    }],
                                    final_tlc_expiry_delta: None,
                                },
                                reply,
                            )
                        }) {
                            build_router_in_flight = true;
                            payment.admission = Admission::BuildRouterPending {
                                rx: router_rx,
                                max_parts,
                                custom_records,
                            };
                            continue;
                        }
                    }
                    if order.hold.is_none() {
                        if let Some(chaos) = self.chaos.as_mut() {
                            chaos.before_immediate_send(
                                &mut self.runtime,
                                &self.coverage,
                                order.to,
                                payment.hash,
                            )?;
                        }
                    }
                    let reply = self.runtime.request(order.from, |reply| {
                        FiberActorCommand::SendPayment(
                            SendPaymentCommand {
                                invoice: Some(payment.invoice.clone()),
                                amount: order.amountless.then_some(order.amount),
                                max_parts: Some(max_parts),
                                max_fee_rate: Some(5),
                                max_fee_amount: order.max_fee_amount,
                                custom_records,
                                tlc_expiry_limit: order.tlc_expiry_limit,
                                timeout: order.timeout,
                                ..Default::default()
                            },
                            reply,
                        )
                    })?;
                    if max_parts > 2 {
                        self.coverage.hit("chaos_wave_mpp_max_parts_gt_2");
                    }
                    payment.admission = Admission::Submitted(reply);
                    self.runtime.note(format_args!(
                        "swarm submit {:?} {}->{} amount={} amountless={} max_parts={max_parts} hash={} hold={:?}",
                        order.kind,
                        NAMES[order.from],
                        NAMES[order.to],
                        order.amount,
                        order.amountless,
                        payment.hash,
                        order.hold.map(|h| h.action)
                    ));
                }
                if let Some(plan) = order.hold {
                    let wait_poll_stride = if payments_len > 1000 {
                        12
                    } else if payments_len > 256 {
                        4
                    } else {
                        2
                    };
                    let skip_hold_poll = matches!(
                        payment.admission,
                        Admission::Scheduled
                            | Admission::Rejected
                            | Admission::DryRunPending { .. }
                            | Admission::BuildRouterPending { .. }
                    ) || matches!(payment.hold_state, HoldState::TriggeredAt(target) if tick < target)
                        || matches!(payment.hold_state, HoldState::Acknowledged)
                        || matches!(payment.hold_state, HoldState::Dispatched(sent_at) if payment.hold_reply.is_some() || tick < sent_at + 40)
                        || (matches!(payment.hold_state, HoldState::WaitingReceived)
                            && (last_hold_poll_ver[idx] == Some(pre_step_disk_ver[order.to])
                                || !(tick + payment.hash.as_ref()[0] as usize)
                                    .is_multiple_of(wait_poll_stride)));
                    if !skip_hold_poll && pre_step_disk_ver[order.to].3 {
                        last_hold_poll_ver[idx] = Some(pre_step_disk_ver[order.to]);
                        let inv_status = pre_step_stores[order.to]
                            .as_ref()
                            .and_then(|store| store.get_invoice_status(&payment.hash));
                        if inv_status == Some(CkbInvoiceStatus::Received) {
                            match payment.hold_state {
                                HoldState::WaitingReceived => {
                                    let target = (tick + plan.delay_ticks)
                                        .max(plan.release_after_tick.unwrap_or(0));
                                    payment.hold_state = HoldState::TriggeredAt(target);
                                }
                                HoldState::TriggeredAt(target) if tick >= target => {
                                    match plan.action {
                                        HoldAction::Settle | HoldAction::Cancel => {
                                            self.dispatch_hold_action(payment, plan.action)?;
                                            self.coverage.hit(match plan.action {
                                                HoldAction::Settle => {
                                                    "chaos_wave_manual_hold_settle"
                                                }
                                                _ => "chaos_wave_manual_hold_cancel",
                                            });
                                        }
                                        HoldAction::Expire => {
                                            self.coverage.hit("chaos_wave_manual_hold_expire");
                                            if order.amountless {
                                                self.coverage
                                                    .hit("chaos_wave_amountless_hold_expire");
                                            }
                                        }
                                    }
                                    payment.hold_state = if plan.action == HoldAction::Expire {
                                        HoldState::Acknowledged
                                    } else {
                                        HoldState::Dispatched(tick)
                                    };
                                }
                                HoldState::Dispatched(sent_at)
                                    if plan.action != HoldAction::Expire
                                        && payment.hold_reply.is_none()
                                        && tick >= sent_at + 40 =>
                                {
                                    // The previous command may have been lost during a restart.
                                    self.dispatch_hold_action(payment, plan.action)?;
                                    payment.hold_state = HoldState::Dispatched(tick);
                                }
                                _ => {}
                            }
                        } else if matches!(
                            inv_status,
                            Some(
                                CkbInvoiceStatus::Paid
                                    | CkbInvoiceStatus::Cancelled
                                    | CkbInvoiceStatus::Expired
                            )
                        ) && matches!(
                            payment.hold_state,
                            HoldState::WaitingReceived
                                | HoldState::TriggeredAt(_)
                                | HoldState::Dispatched(_)
                        ) {
                            payment.hold_state = HoldState::Acknowledged;
                        }
                    }
                }
            }
            drop(pre_step_stores);
            self.step()?;
            if self.runtime.watchtowers.is_some()
                && self.runtime.elapsed().as_millis().is_multiple_of(250)
            {
                self.scan_onchain(ledger.onchain_endpoints(self))?;
            }
            ledger.observe(self)?;

            let mut in_flight = 0;
            let mut active_mpp_count = 0usize;
            let mut pending = 0;
            let mut relays = BTreeSet::new();
            concurrent_dry_runs.retain_mut(|rx| match rx.try_recv() {
                Ok(_) => {
                    self.coverage.hit("in_wave_dry_run_concurrent_inflight");
                    false
                }
                Err(oneshot::error::TryRecvError::Closed) => false,
                Err(oneshot::error::TryRecvError::Empty) => true,
            });
            let throttle_extreme_poll = payments.len() > 256 && prev_pending > 64;
            let ultra_large = payments.len() > 1000 && prev_pending > 128;
            let post_step_disk_ver: Vec<(u64, u64, u64, bool)> = (0..peer_count)
                .map(|n| {
                    let disk = &self.runtime.disks[n];
                    (
                        disk.write_ops(),
                        disk.batch_commits(),
                        disk.power_loss_count(),
                        self.runtime.node_available(n),
                    )
                })
                .collect();
            let raw_stores: Vec<Option<fnn::store::Store>> = (0..peer_count)
                .map(|n| {
                    post_step_disk_ver[n]
                        .3
                        .then(|| self.runtime.store(n).ok())
                        .flatten()
                })
                .collect();
            let cached_stores: Vec<
                Option<crate::oracle::CachedChannelStore<'_, fnn::store::Store>>,
            > = raw_stores
                .iter()
                .map(|opt| opt.as_ref().map(crate::oracle::CachedChannelStore::new))
                .collect();
            for &idx in &active_indices {
                let payment = &mut payments[idx];
                let completed = &mut completed[idx];
                self.observe_hold_reply(payment);
                if *completed {
                    continue;
                }
                let from_disk_ver = post_step_disk_ver[payment.order.from];
                // Exact zero-lag skip: if `payment` is already admitted and `order.from`'s
                // simulated disk has had zero writes, batch commits, power losses, or
                // availability changes since our last poll, neither `get_payment_session` nor
                // `effective_status` can have changed.
                let disk_unchanged = matches!(
                    payment.admission,
                    Admission::Accepted | Admission::ReplyLost
                ) && last_session_poll_ver[idx] == Some(from_disk_ver);
                if disk_unchanged {
                    let active = cached_active[idx];
                    in_flight += usize::from(active);
                    if active {
                        if payment.order.kind == Kind::Mpp {
                            active_mpp_count += 1;
                        }
                        relays.extend(cached_relays[idx].iter().copied());
                    }
                    pending += 1;
                    continue;
                }
                let hold_waiting_barrier = matches!(
                    payment.hold_state,
                    HoldState::TriggeredAt(target) if tick < target
                );
                if (throttle_extreme_poll || hold_waiting_barrier)
                    && payment.order.kind != Kind::Mpp
                    && matches!(
                        payment.admission,
                        Admission::Accepted | Admission::ReplyLost
                    )
                {
                    let stride = match payment.hold_state {
                        HoldState::TriggeredAt(target) if tick < target => {
                            if ultra_large {
                                16
                            } else {
                                8
                            }
                        }
                        HoldState::WaitingReceived
                        | HoldState::None
                        | HoldState::Dispatched(_)
                        | HoldState::Acknowledged => {
                            if ultra_large {
                                8
                            } else {
                                4
                            }
                        }
                        _ => 1,
                    };
                    if stride > 1 && (tick + idx) % stride != 0 {
                        let active = cached_active[idx];
                        in_flight += usize::from(active);
                        if active {
                            relays.extend(cached_relays[idx].iter().copied());
                        }
                        pending += 1;
                        continue;
                    }
                }
                if let Admission::DryRunPending { rx, .. } = &mut payment.admission {
                    match rx.try_recv() {
                        Ok(_) => {
                            if let Ok(store) = self.runtime.store(payment.order.from) {
                                ensure!(
                                    store.get_payment_session(payment.hash).is_none(),
                                    "dry_run SendPayment persisted ghost PaymentSession for {}",
                                    payment.hash
                                );
                            }
                            self.coverage.hit("in_wave_dry_run_checked");
                            let Admission::DryRunPending {
                                max_parts,
                                custom_records,
                                ..
                            } = std::mem::replace(&mut payment.admission, Admission::Scheduled)
                            else {
                                unreachable!()
                            };
                            let order = &payment.order;
                            if self.runtime.node_available(order.from) {
                                if order.hold.is_none() {
                                    if let Some(chaos) = self.chaos.as_mut() {
                                        chaos.before_immediate_send(
                                            &mut self.runtime,
                                            &self.coverage,
                                            order.to,
                                            payment.hash,
                                        )?;
                                    }
                                }
                                let reply = self.runtime.request(order.from, |reply| {
                                    FiberActorCommand::SendPayment(
                                        SendPaymentCommand {
                                            invoice: Some(payment.invoice.clone()),
                                            amount: order.amountless.then_some(order.amount),
                                            max_parts: Some(max_parts),
                                            max_fee_rate: Some(5),
                                            max_fee_amount: order.max_fee_amount,
                                            custom_records,
                                            tlc_expiry_limit: order.tlc_expiry_limit,
                                            timeout: order.timeout,
                                            ..Default::default()
                                        },
                                        reply,
                                    )
                                })?;
                                if max_parts > 2 {
                                    self.coverage.hit("chaos_wave_mpp_max_parts_gt_2");
                                }
                                payment.admission = Admission::Submitted(reply);
                            }
                        }
                        Err(oneshot::error::TryRecvError::Closed) => {
                            payment.admission = Admission::Scheduled;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                }
                if let Admission::BuildRouterPending { rx, .. } = &mut payment.admission {
                    match rx.try_recv() {
                        Ok(router_res) => {
                            build_router_in_flight = false;
                            let Admission::BuildRouterPending {
                                max_parts,
                                custom_records,
                                ..
                            } = std::mem::replace(&mut payment.admission, Admission::Scheduled)
                            else {
                                unreachable!()
                            };
                            let order = &payment.order;
                            if self.runtime.node_available(order.from) {
                                let reply = match router_res {
                                    Ok(router) => {
                                        build_router_succeeded = true;
                                        self.coverage.hit("in_wave_build_and_send_with_router");
                                        self.runtime.request(order.from, |reply| {
                                            FiberActorCommand::SendPaymentWithRouter(
                                                fnn::fiber::payment::SendPaymentWithRouterCommand {
                                                    router: router.router_hops,
                                                    payment_hash: Some(payment.hash),
                                                    invoice: Some(payment.invoice.clone()),
                                                    custom_records,
                                                    ..Default::default()
                                                },
                                                reply,
                                            )
                                        })?
                                    }
                                    Err(_) => self.runtime.request(order.from, |reply| {
                                        FiberActorCommand::SendPayment(
                                            SendPaymentCommand {
                                                invoice: Some(payment.invoice.clone()),
                                                amount: order.amountless.then_some(order.amount),
                                                max_parts: Some(max_parts),
                                                max_fee_rate: Some(5),
                                                max_fee_amount: order.max_fee_amount,
                                                custom_records,
                                                tlc_expiry_limit: order.tlc_expiry_limit,
                                                timeout: order.timeout,
                                                ..Default::default()
                                            },
                                            reply,
                                        )
                                    })?,
                                };
                                payment.admission = Admission::Submitted(reply);
                            }
                        }
                        Err(oneshot::error::TryRecvError::Closed) => {
                            build_router_in_flight = false;
                            payment.admission = Admission::Scheduled;
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                }
                if let Admission::Submitted(reply) = &mut payment.admission {
                    match reply.try_recv() {
                        Ok(Ok(result)) => {
                            ensure!(
                                result.payment_hash == payment.hash,
                                "payment admission changed hash"
                            );
                            payment.admission = Admission::Accepted;
                        }
                        Ok(Err(err)) => {
                            // If `PaymentActor` crashed/stopped (e.g. fatal SQLite fault) after
                            // persisting `PaymentSession` but before replying, `start_payment_with_rpc_reply`
                            // translates the dropped oneshot into `Err("payment actor dropped its startup reply: ...")`.
                            // Treat that ambiguous startup crash as `ReplyLost`, never `Rejected`, so
                            // hold polling and session tracking stay active across restart.
                            if err.contains("payment actor dropped its startup reply") {
                                payment.admission = Admission::ReplyLost;
                            } else {
                                payment.admission = Admission::Rejected;
                            }
                        }
                        Err(oneshot::error::TryRecvError::Closed) => {
                            payment.admission = Admission::ReplyLost
                        }
                        Err(oneshot::error::TryRecvError::Empty) => {}
                    }
                }
                let session = if matches!(
                    payment.admission,
                    Admission::Scheduled
                        | Admission::DryRunPending { .. }
                        | Admission::BuildRouterPending { .. }
                ) {
                    None
                } else {
                    if matches!(
                        payment.admission,
                        Admission::Accepted | Admission::ReplyLost
                    ) {
                        last_session_poll_ver[idx] = Some(from_disk_ver);
                    }
                    raw_stores[payment.order.from]
                        .as_ref()
                        .and_then(|store| store.get_payment_session(payment.hash))
                };
                let inflight_attempts = session.as_ref().map_or(0usize, |session| {
                    session
                        .attempts()
                        .filter(|attempt| attempt.is_inflight())
                        .count()
                });
                let active = inflight_attempts > 0;
                cached_active[idx] = active;
                if active
                    && payment.order.kind == Kind::Mpp
                    && matches!(
                        payment.admission,
                        Admission::Accepted | Admission::ReplyLost
                    )
                {
                    active_mpp_count += 1;
                    if !multishard_mpp_observed && inflight_attempts >= 2 {
                        self.coverage.hit("in_wave_multishard_mpp_split");
                        multishard_mpp_observed = true;
                    }
                }
                // Concurrent API Collider: fire a live `dry_run: true` with the EXACT same
                // `payment_hash` against active (`Created`/`Inflight`) AND recently `Failed`
                // sessions to verify actor/timer/index isolation across all session states.
                let failed_session = session
                    .as_ref()
                    .is_some_and(|s| s.status == PaymentStatus::Failed);
                if (active || failed_session)
                    && concurrent_dry_run_hashes.len() < 12
                    && (concurrent_dry_run_hashes.is_empty()
                        || payment.hash.as_ref()[2].is_multiple_of(8))
                    && self.runtime.node_available(payment.order.from)
                    && concurrent_dry_run_hashes.insert(payment.hash)
                {
                    if failed_session {
                        self.coverage.hit("in_wave_dry_run_concurrent_failed");
                    }
                    let collider_max_parts = if payment.order.kind == Kind::Mpp {
                        Some(2 + u64::from(payment.hash.as_ref()[0] % 3))
                    } else {
                        None
                    };
                    if let Ok(rx) = self.runtime.request(payment.order.from, |reply| {
                        FiberActorCommand::SendPayment(
                            SendPaymentCommand {
                                invoice: Some(payment.invoice.clone()),
                                amount: payment.order.amountless.then_some(payment.order.amount),
                                max_parts: collider_max_parts,
                                max_fee_rate: Some(5),
                                dry_run: true,
                                ..Default::default()
                            },
                            reply,
                        )
                    }) {
                        concurrent_dry_runs.push(rx);
                    }
                }
                cached_relays[idx].clear();
                if let Some(session) = session.as_ref().filter(|_| self.chaos.is_some()) {
                    for attempt in session.attempts().filter(|attempt| attempt.is_inflight()) {
                        let hops = &attempt.route.nodes;
                        for hop in hops.iter().skip(1).take(hops.len().saturating_sub(2)) {
                            if let Some(node) = self
                                .runtime
                                .peers
                                .iter()
                                .position(|peer| *peer == hop.pubkey)
                            {
                                relays.insert(node);
                                if !cached_relays[idx].contains(&node) {
                                    cached_relays[idx].push(node);
                                }
                            }
                        }
                    }
                }
                in_flight += usize::from(active);
                let reply_pending = matches!(
                    payment.admission,
                    Admission::Scheduled
                        | Admission::DryRunPending { .. }
                        | Admission::BuildRouterPending { .. }
                        | Admission::Submitted(_)
                );
                let status_pending = match session {
                    Some(session) => {
                        let status = if let Some(cached) = cached_stores
                            .get(payment.order.from)
                            .and_then(|c| c.as_ref())
                        {
                            session.effective_status(cached)
                        } else {
                            self.swarm_status(payment, &session)?
                        };
                        !status.is_final()
                    }
                    None => {
                        matches!(payment.admission, Admission::Accepted)
                            || (matches!(payment.admission, Admission::ReplyLost)
                                && self.runtime.store(payment.order.from).is_err())
                    }
                };
                let unfinished = reply_pending || status_pending;
                pending += usize::from(unfinished);
                *completed =
                    !unfinished && !active && self.runtime.node_available(payment.order.from);
            }
            active_indices.retain(|&idx| !completed[idx] || payments[idx].hold_reply.is_some());
            drop(cached_stores);
            drop(raw_stores);
            peak = peak.max(in_flight);
            if !mpp_burst_observed && active_mpp_count >= 2 {
                self.coverage.hit("in_wave_concurrent_mpp_burst");
                mpp_burst_observed = true;
            }
            if (!hot_edge_saturated || !bidir_hot_saturated)
                && in_flight >= 20
                && tick.is_multiple_of(4)
            {
                for edge in &ledger.edges {
                    for node in [edge.sender, edge.receiver] {
                        let Some(st) = self.runtime.channel(node, &edge.channel) else {
                            continue;
                        };
                        let off = st.tlc_state.offered_tlcs.tlcs.len();
                        let rec = st.tlc_state.received_tlcs.tlcs.len();
                        if !hot_edge_saturated
                            && (off >= MAX_TLC_NUMBER_IN_FLIGHT as usize
                                || rec >= MAX_TLC_NUMBER_IN_FLIGHT as usize)
                        {
                            self.coverage.hit("swarm_hot_edge_tlc_saturated");
                            hot_edge_saturated = true;
                        }
                        if !bidir_hot_saturated && off >= 10 && rec >= 10 {
                            self.coverage
                                .hit("in_wave_bidirectional_hot_edge_saturation");
                            bidir_hot_saturated = true;
                        }
                    }
                }
            }
            if let Some(scheduler) = in_wave_chaos.as_deref_mut() {
                scheduler.advance(self, tick, in_flight, payments)?;
            }
            let (chaos_active_count, chaos_drained) =
                self.chaos.as_mut().map_or((0usize, true), |chaos| {
                    chaos.set_relays(relays);
                    (
                        chaos.active_fault_count(),
                        chaos.quiescent(self.runtime.elapsed()),
                    )
                });
            let window_active_count = faults.iter().filter(|w| w.is_active()).count();
            let concurrent_faults = chaos_active_count + window_active_count;
            if in_flight > 0 && concurrent_faults > 0 {
                faults_during_payment = true;
                max_concurrent_faults = max_concurrent_faults.max(concurrent_faults);
            }
            if tick >= last_fault
                && chaos_drained
                && pending == 0
                && in_flight == 0
                && concurrent_dry_runs.is_empty()
                && payments.iter().all(|payment| payment.hold_reply.is_none())
                && in_wave_chaos.as_ref().is_none_or(|s| !s.has_active_close())
                && ledger.channels_drained(self)
            {
                if let Some(scheduler) = in_wave_chaos.as_deref_mut() {
                    scheduler.finish(self)?;
                }
                for node in 0..self.runtime.peers.len() {
                    self.wait_payment_actor(node)?;
                }
                ledger.observe_full(self)?;
                let distinct_fault_categories = self
                    .chaos
                    .as_ref()
                    .map_or(0, super::faults::Chaos::distinct_fired_categories);
                self.runtime.note(format_args!(
                    "swarm {phase} drained peak_inflight={peak} faults_during_payment={faults_during_payment} max_concurrent_faults={max_concurrent_faults} distinct_fault_categories={distinct_fault_categories}"
                ));
                if in_wave_chaos.is_some() {
                    self.run_wave_closing_cut()?;
                }
                return Ok(WaveResult {
                    peak,
                    fault_overlapped_payment: faults_during_payment,
                    max_concurrent_faults,
                    distinct_fault_categories,
                });
            }
            prev_pending = pending;
            let completed_count = completed.iter().filter(|&&done| done).count();
            if self.runtime.watchtowers.is_some()
                && tick.is_multiple_of(8)
                && (!ledger.onchain_endpoints(self).is_empty() || cached_onchain_sig.2)
            {
                cached_onchain_sig = self.onchain_drain_state();
            }
            let onchain_sig = if self.runtime.watchtowers.is_some() {
                cached_onchain_sig
            } else {
                (0, 0, false)
            };
            let progress_sig = (
                completed_count,
                pending,
                in_flight,
                ledger.fulfillment_count(),
                onchain_sig,
            );
            if tick >= last_fault && tick >= last_order && chaos_drained {
                if progress_sig != last_progress_sig {
                    last_progress_sig = progress_sig;
                    quiet_ticks = 0;
                } else {
                    quiet_ticks += 1;
                }
            } else {
                last_progress_sig = progress_sig;
                quiet_ticks = 0;
            }
            let hold_action_pending = payments
                .iter()
                .any(|p| matches!(p.hold_state, HoldState::TriggeredAt(_)));
            let non_hold_pending = payments
                .iter()
                .zip(&completed)
                .any(|(p, &done)| !done && p.order.hold.is_none() && p.order.kind != Kind::Mpp);
            tick += 1;
            let quiet_hold_ready = quiet_ticks >= QUIET_FAST_FORWARD_TICKS
                && !hold_action_pending
                && !non_hold_pending
                && !onchain_sig.2;
            let quiet_onchain_ready =
                quiet_ticks >= QUIET_FAST_FORWARD_TICKS && !hold_action_pending && onchain_sig.2;
            if (tick == max_ticks || quiet_hold_ready || quiet_onchain_ready)
                && tick >= last_fault
                && chaos_drained
                && max_ticks < hard_max_ticks
            {
                let hold_expire_target = (tick == max_ticks || quiet_hold_ready)
                    .then(|| self.next_pending_hold_expire_at(payments))
                    .flatten();
                let expiring_hold_target = (hold_expire_target.is_none()
                    && (tick == max_ticks || quiet_hold_ready))
                    .then(|| self.next_expiring_hold_tlc_target(payments))
                    .flatten();
                if let Some(hold_target_ms) = hold_expire_target {
                    // Never teleport past an earlier live TLC's expiry in one step, which
                    // would collapse multi-hop CLTV safety margins simultaneously.
                    let target_ms = self
                        .earliest_live_tlc_expiry()
                        .map_or(hold_target_ms, |earliest| earliest.min(hold_target_ms));
                    self.advance_clock_past(target_ms);
                    if let Some(mut chaos) = self.chaos.take() {
                        let focus: Vec<usize> = payments
                            .iter()
                            .zip(&completed)
                            .filter(|(_, &done)| !done)
                            .flat_map(|(p, _)| [p.order.from, p.order.to])
                            .collect();
                        let burst_res = chaos.arm_post_expiry_burst(
                            &mut self.runtime,
                            &self.coverage,
                            super::faults::PostExpiryBurstKind::HoldExpire,
                            &focus,
                            None,
                        );
                        self.chaos = Some(chaos);
                        burst_res?;
                    }
                    self.trigger_channel_maintenance(0..self.runtime.peers.len())?;
                    quiet_ticks = 0;
                    max_ticks = max_ticks.max((tick + PHASE_TICKS).min(hard_max_ticks));
                    self.runtime.note(format_args!(
                        "swarm {phase} fast-forwarding virtual clock to {target_ms} for pending hold TLC timeout (hold_target={hold_target_ms})"
                    ));
                } else if let Some(hold_target_ms) = expiring_hold_target {
                    let target_ms = self
                        .earliest_live_tlc_expiry()
                        .map_or(hold_target_ms, |earliest| earliest.min(hold_target_ms));
                    self.advance_clock_past(target_ms);
                    if let Some(mut chaos) = self.chaos.take() {
                        let focus: Vec<usize> = payments
                            .iter()
                            .zip(&completed)
                            .filter(|(_, &done)| !done)
                            .flat_map(|(p, _)| [p.order.from, p.order.to])
                            .collect();
                        let burst_res = chaos.arm_post_expiry_burst(
                            &mut self.runtime,
                            &self.coverage,
                            super::faults::PostExpiryBurstKind::HoldExpire,
                            &focus,
                            None,
                        );
                        self.chaos = Some(chaos);
                        burst_res?;
                    }
                    self.trigger_channel_maintenance(0..self.runtime.peers.len())?;
                    quiet_ticks = 0;
                    max_ticks = max_ticks.max((tick + PHASE_TICKS).min(hard_max_ticks));
                    self.runtime.note(format_args!(
                        "swarm {phase} fast-forwarding virtual clock to {target_ms} for HoldAction::Expire (hold_target={hold_target_ms})"
                    ));
                } else if self.runtime.watchtowers.is_some() {
                    if let Some(expiry) = ledger.next_onchain_expiry(self) {
                        // Never teleport past an earlier live downstream hop's TLC expiry, or an
                        // upstream force-closed channel can time out before its downstream hop.
                        let target_ms = self
                            .earliest_live_tlc_expiry()
                            .map_or(expiry, |earliest| earliest.min(expiry));
                        // The fault schedule uses Turmoil elapsed time. Only the Unix clock
                        // shared by Fiber and the synthetic CKB advances between faults.
                        self.drain_external_watchtowers()?;
                        last_onchain_state = self.onchain_drain_state();
                        nudged_final_delay = false;
                        self.advance_clock_past(target_ms);
                        let focus_nodes: Vec<usize> =
                            ledger.onchain_endpoints(self).into_iter().collect();
                        let focus_ch = ledger.onchain_channels(self).first().copied();
                        if let Some(mut chaos) = self.chaos.take() {
                            let burst_res = chaos.arm_post_expiry_burst(
                                &mut self.runtime,
                                &self.coverage,
                                super::faults::PostExpiryBurstKind::OnchainSweep,
                                &focus_nodes,
                                focus_ch,
                            );
                            self.chaos = Some(chaos);
                            burst_res?;
                        }
                        self.trigger_channel_maintenance(0..self.runtime.peers.len())?;
                        quiet_ticks = 0;
                        max_ticks = max_ticks.max((tick + PHASE_TICKS).min(hard_max_ticks));
                    } else if tick == max_ticks {
                        let current = self.onchain_drain_state();
                        if current.0 > last_onchain_state.0
                            || (current.2 && current.1 < last_onchain_state.1)
                        {
                            last_onchain_state = current;
                            nudged_final_delay = false;
                            max_ticks = (max_ticks + PHASE_TICKS).min(hard_max_ticks);
                            self.runtime.note(format_args!(
                                "swarm {phase} extending drain budget on on-chain progress settlements={} unresolved_tlcs={}",
                                current.0, current.1
                            ));
                        } else if current.2 && !nudged_final_delay {
                            self.drain_external_watchtowers()?;
                            last_onchain_state = current;
                            nudged_final_delay = true;
                            self.advance_clock_past(self.clock_ms());
                            max_ticks = (max_ticks + PHASE_TICKS).min(hard_max_ticks);
                        }
                    }
                }
            }
        }
        let states: Vec<_> = payments
            .iter()
            .map(|payment| {
                let session = if matches!(payment.admission, Admission::Scheduled) {
                    None
                } else {
                    self.swarm_session(payment)
                };
                let status = session.as_ref().map(|session| session.status);
                let inv_status = self
                    .runtime
                    .store(payment.order.to)
                    .ok()
                    .and_then(|s| s.get_invoice_status(&payment.hash));
                let hold_rows = self
                    .runtime
                    .store(payment.order.to)
                    .ok()
                    .map(|s| s.get_payment_hold_tlcs(payment.hash).len())
                    .unwrap_or(0);
                let unfinished_attempts =
                    session
                        .filter(|session| !session.status.is_final())
                        .map(|session| {
                            session
                                .attempts()
                                .map(|attempt| {
                                    (attempt.id, attempt.status, attempt.last_error.clone())
                                })
                                .collect::<Vec<_>>()
                        });
                let hold_diag = if unfinished_attempts.is_some() && payment.order.hold.is_some() {
                    Some((
                        format!("{:?}", payment.hold_state),
                        inv_status,
                        hold_rows,
                        matches!(payment.admission, Admission::Rejected),
                    ))
                } else {
                    None
                };
                (payment.hash, status, unfinished_attempts, hold_diag)
            })
            .collect();
        bail!(
            "swarm {phase} failed to drain after {} virtual ms\npayments (hash, status, attempts for non-final sessions): {states:?}\nchannels: {:#?}",
            TICK.as_millis() * (max_ticks - last_order) as u128,
            ledger.channel_diagnostics(self)
        )
    }

    fn swarm_session(&self, payment: &Payment) -> Option<PaymentSession> {
        if !self.runtime.node_available(payment.order.from) {
            return None;
        }
        self.runtime.nodes.borrow()[payment.order.from]
            .node
            .as_ref()?
            .store
            .get_payment_session(payment.hash)
    }

    fn swarm_status(&self, payment: &Payment, session: &PaymentSession) -> Result<PaymentStatus> {
        let nodes = self.runtime.nodes.borrow();
        let payer = nodes[payment.order.from]
            .node
            .as_ref()
            .context("payer offline")?;
        Ok(session.effective_status(&payer.store))
    }

    fn earliest_live_tlc_expiry(&self) -> Option<u64> {
        let now = self.clock_ms();
        let mut earliest: Option<u64> = None;
        for node in 0..self.runtime.peers.len() {
            let Ok(store) = self.runtime.store(node) else {
                continue;
            };
            for (_, ch_id, ch_state) in store.get_channel_states(None) {
                if ch_state.is_closed() {
                    continue;
                }
                let Some(state) = self.runtime.channel(node, &ch_id) else {
                    continue;
                };
                for tlc in state.tlc_state.all_tlcs() {
                    if !tlc
                        .applied_flags
                        .contains(fnn::fiber_types::AppliedFlags::REMOVE)
                        && tlc.expiry > now
                    {
                        earliest = Some(earliest.map_or(tlc.expiry, |cur| cur.min(tlc.expiry)));
                    }
                }
            }
        }
        earliest
    }

    fn next_pending_hold_expire_at(&self, payments: &[Payment]) -> Option<u64> {
        let now = self.clock_ms();
        let mut by_receiver: std::collections::BTreeMap<usize, BTreeSet<Hash256>> =
            std::collections::BTreeMap::new();
        for payment in payments {
            by_receiver
                .entry(payment.order.to)
                .or_default()
                .insert(payment.hash);
        }
        let mut target: Option<u64> = None;
        for (receiver, hashes) in by_receiver {
            let Ok(store) = self.runtime.store(receiver) else {
                continue;
            };
            // Single prefix scan per receiver instead of per-payment SQLite lookups.
            for (hash, holds) in store.get_node_hold_tlcs() {
                if !hashes.contains(&hash) {
                    continue;
                }
                // Only fast-forward `DEFAULT_HOLD_TLC_TIMEOUT` for holds on non-Received invoices
                // (e.g. late-arriving partial MPP shards). Received manual holds ignore
                // `hold.expire_at` and are handled by `next_expiring_hold_tlc_target`.
                if store.get_invoice_status(&hash) == Some(CkbInvoiceStatus::Received) {
                    continue;
                }
                for hold in holds {
                    if hold.hold_expire_at > now {
                        target = Some(
                            target.map_or(hold.hold_expire_at, |cur| cur.min(hold.hold_expire_at)),
                        );
                    }
                }
            }
        }
        target
    }

    fn next_expiring_hold_tlc_target(&self, payments: &[Payment]) -> Option<u64> {
        let now = self.clock_ms();
        let mut by_receiver: std::collections::BTreeMap<usize, BTreeSet<Hash256>> =
            std::collections::BTreeMap::new();
        for payment in payments {
            if !matches!(
                payment.order.hold,
                Some(HoldPlan {
                    action: HoldAction::Expire,
                    ..
                })
            ) {
                continue;
            }
            by_receiver
                .entry(payment.order.to)
                .or_default()
                .insert(payment.hash);
        }
        let mut target: Option<u64> = None;
        let half_safety = fnn::fiber::config::MIN_TLC_EXPIRY_DELTA / 2;
        for (receiver, mut hashes) in by_receiver {
            let Ok(store) = self.runtime.store(receiver) else {
                continue;
            };
            hashes.retain(|h| {
                !matches!(
                    store.get_invoice_status(h),
                    Some(
                        CkbInvoiceStatus::Paid
                            | CkbInvoiceStatus::Cancelled
                            | CkbInvoiceStatus::Expired
                    )
                )
            });
            if hashes.is_empty() {
                continue;
            }
            for (_, ch_id, ch_state) in store.get_channel_states(None) {
                if !matches!(
                    ch_state,
                    fnn::fiber::ChannelState::ChannelReady
                        | fnn::fiber::ChannelState::ShuttingDown(_)
                ) {
                    continue;
                }
                let Some(state) = self.runtime.channel(receiver, &ch_id) else {
                    continue;
                };
                // `2/3 * commitment_delay_epoch > MIN_TLC_EXPIRY_DELTA` (see `fiber/config.rs`),
                // so `tlc.expiry - MIN_TLC_EXPIRY_DELTA / 2` lands strictly inside the receiver's
                // off-chain `ExpiryTooSoon` maintenance window without crossing `tlc.expiry`
                // (where the sender would force-close).
                for tlc in state.tlc_state.get_committed_received_tlcs() {
                    if hashes.contains(&tlc.payment_hash) && tlc.forwarding_tlc.is_none() {
                        let wake_at = tlc.expiry.saturating_sub(half_safety);
                        if wake_at > now {
                            target = Some(target.map_or(wake_at, |cur| cur.min(wake_at)));
                        }
                    }
                }
            }
        }
        target
    }

    fn onchain_drain_state(&self) -> (usize, usize, bool) {
        let mut settled_txs = 0usize;
        let mut unresolved_tlcs = 0usize;
        let mut any_waiting = false;
        let mut seen_commitments = BTreeSet::new();
        for node in 0..self.runtime.peers.len() {
            let Ok(store) = self.runtime.store(node) else {
                continue;
            };
            for (_, channel_id, ch_state) in store.get_channel_states(None) {
                if !matches!(ch_state, fnn::fiber::ChannelState::Closed(_)) {
                    continue;
                }
                let Some(state) = self.runtime.channel(node, &channel_id) else {
                    continue;
                };
                let waiting = state.is_waiting_onchain_settlement();
                if waiting {
                    any_waiting = true;
                }
                let Some(commitment) = state.shutdown_transaction_hash.clone().map(Hash256::from)
                else {
                    continue;
                };
                if seen_commitments.insert(commitment) {
                    settled_txs += self.runtime.chain.commitment_settlements(commitment).len();
                }
                if waiting {
                    if let Some(record) = store.get_shutdown_settlement_record(&channel_id) {
                        if Hash256::from(record.shutdown_tx_hash) == commitment {
                            unresolved_tlcs += record
                                .settlement_data
                                .tlcs
                                .iter()
                                .filter(|tlc| {
                                    let id = if record.for_remote {
                                        tlc.tlc_id
                                    } else {
                                        tlc.tlc_id.flip()
                                    };
                                    store
                                        .get_onchain_tlc_settlement(
                                            &channel_id,
                                            id,
                                            &tlc.payment_hash,
                                        )
                                        .is_none()
                                })
                                .count();
                        }
                    }
                }
            }
        }
        (settled_txs, unresolved_tlcs, any_waiting)
    }
}

fn order(tick: usize, from: usize, kind: Kind, amount: u128) -> Order {
    let to = if kind == Kind::Direct {
        from ^ 1
    } else {
        from ^ 3
    };
    Order {
        tick,
        from,
        to,
        kind,
        amount,
        amountless: false,
        hold: None,
        hash_algorithm: HashAlgorithm::CkbHash,
        with_custom_records: false,
        tlc_expiry_limit: None,
        timeout: None,
        max_fee_amount: None,
        pinned_channel_outpoint: None,
    }
}
