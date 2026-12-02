use std::collections::BTreeSet;
use std::time::Duration;

use crate::sqlite_vfs::{BatchTarget, DiskFault};
use anyhow::Result;
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::types::{
    AddTlc, ChannelReadyV2, ClosingSignedV2, CommitmentSignedV2, FiberMessage,
    ReestablishChannelV2, RemoveTlc,
};
use fnn::fiber::Hash256;
use fnn::fiber_types::schema::{
    CKB_INVOICE_STATUS_PREFIX, HOLD_TLC_PREFIX, PAYMENT_SESSION_PREFIX, PREIMAGE_PREFIX,
};
use fnn::fiber_types::{HashAlgorithm, RemoveTlcFulfill, RemoveTlcReason};
use rand::rngs::StdRng;
use rand::seq::IteratorRandom;
use rand::{Rng, SeedableRng};
use serde_json::{json, Value};

use crate::harness::Harness;
use crate::host::{
    AdversarialDelayRule, FrameKindFilter, FrameLoss, FrameMatcher, InjectedWireAction, TcpFault,
    NAMES,
};
use crate::tower::{TowerMode, TowerRpcFault};

use super::{Fault, Injection, MailboxTarget, ProtocolPoint};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Node(usize),
    Link(usize, usize),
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
    expires: Duration,
    fault: Injection,
}

pub(in crate::scenario) struct Chaos {
    rng: StdRng,
    next: Duration,
    stop: Option<Duration>,
    opening_deadline: Option<Duration>,
    active: Vec<Active>,
    protected_open: Option<(usize, usize)>,
    protected_node: Option<usize>,
    cuts: Vec<Cut>,
    relays: BTreeSet<usize>,
    launched: usize,
    funding_cuts: usize,
    want_payment_cut: Option<(ProtocolPoint, Duration)>,
    long_delay_rng: Option<StdRng>,
    adversarial_rng: Option<StdRng>,
    storage_chaos_rng: Option<StdRng>,
    batch_meta_rng: Option<StdRng>,
}

impl Chaos {
    pub(in crate::scenario) fn new(seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x6368_616f_7364_7374);
        Self {
            next: Duration::from_millis(rng.random_range(5..=30)),
            rng,
            stop: None,
            opening_deadline: None,
            active: Vec::new(),
            protected_open: None,
            protected_node: None,
            cuts: Vec::new(),
            relays: BTreeSet::new(),
            launched: 0,
            funding_cuts: 0,
            want_payment_cut: None,
            long_delay_rng: super::long_delay_rng(seed),
            adversarial_rng: None,
            storage_chaos_rng: None,
            batch_meta_rng: None,
        }
    }

    pub(in crate::scenario) fn with_adversarial(mut self, seed: u64) -> Self {
        self.adversarial_rng = Some(StdRng::seed_from_u64(seed ^ 0x6164_7663_6861_6f73));
        self
    }

    pub(in crate::scenario) fn with_storage_chaos(mut self, seed: u64) -> Self {
        self.storage_chaos_rng = Some(StdRng::seed_from_u64(seed ^ 0x7374_6f72_6167_6563));
        self.batch_meta_rng = Some(StdRng::seed_from_u64(seed ^ 0x6d65_7461_6261_7463));
        self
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
        self.protected_open = None;
        self.opening_deadline = Some(harness.elapsed() + Duration::from_millis(250));
        if self.cuts.is_empty() && (self.funding_cuts == 0 || self.rng.random_ratio(1, 4)) {
            let node = if self.rng.random() { a } else { b };
            let preceding_hits = if self.funding_cuts == 0 {
                0
            } else {
                self.rng.random_range(0..2)
            };
            self.arm_cut(
                harness,
                coverage,
                node,
                channel,
                ProtocolPoint::FundingPersisted,
                preceding_hits,
                harness.elapsed() + Duration::from_secs(10),
            )?;
            self.funding_cuts += 1;
        }
        Ok(())
    }

    /// Release all currently armed protocol pause cuts before temporarily suspending `Chaos`.
    /// Without this, a channel actor paused on a cut (e.g. `ReestablishBeforePersist`) would
    /// remain frozen while `self.chaos` is taken out of the driver.
    pub(in crate::scenario) fn release_cuts(&mut self, harness: &mut Harness) {
        for cut in self.cuts.drain(..) {
            cut.fault.heal(harness);
        }
    }

    pub(in crate::scenario) fn finish_open(&mut self, harness: &Harness) {
        self.opening_deadline = None;
        let mut idx = 0;
        while idx < self.cuts.len() {
            if matches!(self.cuts[idx].point, ProtocolPoint::FundingPersisted) {
                let cut = self.cuts.remove(idx);
                // Note: `coverage.arm("pause:FundingPersisted")` was already recorded at arm time,
                // so a missed boundary remains visible to `--assert-coverage` rather than hidden.
                harness.note(format_args!(
                    "chaos missed persisted boundary node={} channel={}",
                    NAMES[cut.node], cut.channel
                ));
            } else {
                idx += 1;
            }
        }
    }

    pub(in crate::scenario) fn arm_payment_cut(
        &mut self,
        _harness: &mut Harness,
        _coverage: &crate::oracle::CoverageTracker,
        _channel: Hash256,
        _node: usize,
        relay: bool,
        expires: Duration,
    ) -> Result<()> {
        if self.cuts.is_empty() {
            let point = if relay {
                match self.rng.random_range(0..8) {
                    0 => ProtocolPoint::ForwardFulfill,
                    1 => ProtocolPoint::CommitmentAck,
                    2 => ProtocolPoint::CommitmentSignedPersisted,
                    3 => ProtocolPoint::RemoveConfirmedBeforeRelay,
                    4 => ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify,
                    5 => ProtocolPoint::AttemptPreimagePersistedBeforeSession,
                    6 => ProtocolPoint::InboundCommittedBeforeApplyAdd,
                    _ => ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck,
                }
            } else {
                match self.rng.random_range(0..7) {
                    0 => ProtocolPoint::CommitmentAck,
                    1 => ProtocolPoint::CommitmentSignedPersisted,
                    2 => ProtocolPoint::RemoveConfirmedBeforeRelay,
                    3 => ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify,
                    4 => ProtocolPoint::AttemptPreimagePersistedBeforeSession,
                    5 => ProtocolPoint::InboundCommittedBeforeApplyAdd,
                    _ => ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck,
                }
            };
            // Defer binding `(node, channel)` until a real in-flight TLC is observed on an
            // active channel, so payment cuts target real live traffic instead of idle branches.
            self.want_payment_cut = Some((point, expires));
        }
        Ok(())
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
            point,
            preceding_hits,
            expires,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn arm_cut(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        node: usize,
        channel: Hash256,
        point: ProtocolPoint,
        preceding_hits: usize,
        expires: Duration,
    ) -> Result<()> {
        harness.note(format_args!(
            "chaos arm {point:?} node={} channel={channel} occurrence={}",
            NAMES[node],
            preceding_hits + 1
        ));
        let watched_payment = matches!(
            point,
            ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
                | ProtocolPoint::AttemptPreimagePersistedBeforeSession
                | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck
        )
        .then(|| {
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
        })
        .flatten();
        coverage.arm(format!("pause:{point:?}"));
        self.cuts.push(Cut {
            node,
            channel,
            point,
            watched_payment,
            expires,
            fault: Fault::ProtocolPause {
                node,
                channel,
                point,
                preceding_hits,
            }
            .inject(harness)?,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::scenario) fn arm_sqlite_batch(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        node: usize,
        fault: DiskFault,
        batch: BatchTarget,
        label: &'static str,
        expires: Duration,
    ) -> Result<()> {
        coverage.arm(format!("chaos:{label}"));
        self.active.push(Active {
            target: Target::Node(node),
            ends: expires,
            fault: Fault::Sqlite {
                node,
                fault,
                batch: Some(batch),
            }
            .inject(harness)?,
            label,
        });
        Ok(())
    }

    pub(in crate::scenario) fn stop_at(&mut self, time: Duration) {
        self.stop = Some(time);
    }

    pub(in crate::scenario) fn quiescent(&self, now: Duration) -> bool {
        self.stop.is_some_and(|stop| now >= stop) && self.active.is_empty() && self.cuts.is_empty()
    }

    pub(in crate::scenario) fn fault_active(&self) -> bool {
        !self.active.is_empty()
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
                active.fault.heal(harness);
                if hit {
                    coverage.record_fired(format!("chaos:{}", active.label), 1);
                }
                if (active.label == "blackhole" || active.label == "adv-delay-ooo") && hit {
                    if let Target::Link(a, b) = active.target {
                        harness.reset_link(a, b);
                    }
                }
                if active.label == "crash"
                    && self.stop.is_none_or(|stop| now < stop)
                    && self.cuts.len() < 2
                    && self.rng.random_ratio(1, 3)
                {
                    if let Target::Node(node) = active.target {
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
                harness.note(format_args!("chaos end {} hit={hit}", active.label));
            } else {
                index += 1;
            }
        }

        let healing = self.stop.is_some_and(|stop| now >= stop);
        if !healing && self.cuts.is_empty() {
            if let Some((point, expires)) = self.want_payment_cut {
                if expires <= now {
                    self.want_payment_cut = None;
                } else {
                    let target = match point {
                        ProtocolPoint::ForwardFulfill => find_inflight_relay_hop(harness),
                        ProtocolPoint::CommitmentAck
                        | ProtocolPoint::CommitmentSignedPersisted
                        | ProtocolPoint::RemoveConfirmedBeforeRelay => {
                            find_inflight_tlc_channel(harness)
                        }
                        ProtocolPoint::InboundCommittedBeforeApplyAdd => {
                            find_inflight_unapplied_inbound_add_channel(harness)
                        }
                        ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
                        | ProtocolPoint::AttemptPreimagePersistedBeforeSession
                        | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck => {
                            find_inflight_payer_hop(harness)
                        }
                        _ => None,
                    };
                    if let Some((node, channel)) = target {
                        self.want_payment_cut = None;
                        self.arm_cut(harness, coverage, node, channel, point, 0, expires)?;
                    }
                }
            }
        }
        let mut cut_idx = 0;
        while cut_idx < self.cuts.len() {
            let hit = self.cuts[cut_idx].fault.hit(harness);
            let pending_on_cut = match self.cuts[cut_idx].point {
                ProtocolPoint::ForwardFulfill => harness
                    .channel(self.cuts[cut_idx].node, &self.cuts[cut_idx].channel)
                    .is_some_and(|state| {
                        state.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                            tlc.forwarding_tlc.is_some()
                                && !matches!(
                                    tlc.removed_reason,
                                    Some(fnn::fiber_types::RemoveTlcReason::RemoveTlcFail(_))
                                )
                        })
                    }),
                ProtocolPoint::CommitmentAck
                | ProtocolPoint::CommitmentSignedPersisted
                | ProtocolPoint::RemoveConfirmedBeforeRelay
                | ProtocolPoint::InboundCommittedBeforeApplyAdd => harness
                    .channel(self.cuts[cut_idx].node, &self.cuts[cut_idx].channel)
                    .is_some_and(|state| state.any_tlc_pending() || state.tlc_state.waiting_ack),
                ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
                | ProtocolPoint::AttemptPreimagePersistedBeforeSession
                | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck => harness
                    .channel(self.cuts[cut_idx].node, &self.cuts[cut_idx].channel)
                    .is_some_and(|state| has_payer_attempt_work(&state)),
                ProtocolPoint::ReestablishBeforePersist => harness
                    .channel(self.cuts[cut_idx].node, &self.cuts[cut_idx].channel)
                    .is_none_or(|state| state.reestablishing),
                _ => false,
            };
            let abandoned_relay_hop = !hit
                && !healing
                && matches!(self.cuts[cut_idx].point, ProtocolPoint::ForwardFulfill)
                && !pending_on_cut;
            let abandoned_payer_hop = !hit
                && !healing
                && matches!(
                    self.cuts[cut_idx].point,
                    ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify
                        | ProtocolPoint::AttemptPreimagePersistedBeforeSession
                        | ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck
                )
                && !pending_on_cut;
            if hit
                || abandoned_relay_hop
                || abandoned_payer_hop
                || (healing && !pending_on_cut)
                || self.cuts[cut_idx].expires <= now
            {
                let cut = self.cuts.remove(cut_idx);
                if hit && harness.node_available(cut.node) {
                    coverage.record_fired(format!("pause:{:?}", cut.point), 1);
                    harness.note(format_args!(
                        "chaos hit {:?} node={} channel={}",
                        cut.point, NAMES[cut.node], cut.channel
                    ));
                    self.crash(harness, coverage, cut.node, now)?;
                } else {
                    if let Some(payment_hash) = cut.watched_payment {
                        let payment_succeeded = harness.store(cut.node).is_ok_and(|store| {
                            store.get_persisted_payment_status(
                                fnn::fiber_types::PaymentSessionKey::from(payment_hash),
                            ) == Some(fnn::fiber::PaymentStatus::Success)
                        });
                        if !payment_succeeded {
                            coverage.disarm(format!("pause:{:?}", cut.point));
                        }
                    }
                    if (abandoned_relay_hop || abandoned_payer_hop) && cut.expires > now {
                        // The watched forwarded TLC failed/cancelled instead of fulfilling; watch the
                        // next active relay hop in the wave rather than sitting idle on a finished hop.
                        self.want_payment_cut = Some((cut.point, cut.expires));
                    }
                }
                cut.fault.heal(harness);
            } else {
                cut_idx += 1;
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
        self.next = now + Duration::from_millis(self.rng.random_range(35..=85));

        if self.launched > 1
            && self
                .storage_chaos_rng
                .as_mut()
                .is_some_and(|rng| rng.random_ratio(1, 10))
            && self.launch_storage_fault(harness, coverage, now)?
        {
            self.launched += 1;
            return Ok(());
        }

        if self.launched > 0
            && self
                .adversarial_rng
                .as_mut()
                .is_some_and(|rng| rng.random_ratio(1, 3))
            && self.launch_adversarial(harness, coverage, now)?
        {
            self.launched += 1;
            return Ok(());
        }

        // Start with a crash so even a short startup exercises recovery. Later
        // choices use the same seeded stream through funding and payment waves.
        let action = if self.launched == 0 {
            0
        } else {
            self.rng.random_range(0..=4)
        };
        if action <= 1 {
            let relay = action == 1 && !self.relays.is_empty();
            let candidates = (0..harness.peers.len())
                .filter(|&node| {
                    harness.node_available(node)
                        && self.protected_node != Some(node)
                        && !self.cuts.iter().any(|cut| cut.node == node)
                        && !self
                            .active
                            .iter()
                            .any(|active| active.target == Target::Node(node))
                        && !self
                            .protected_open
                            .is_some_and(|(a, b)| node == a || node == b)
                        && (!relay || self.relays.contains(&node))
                })
                .collect::<Vec<_>>();
            if let Some(node) = candidates.into_iter().choose(&mut self.rng) {
                self.crash(harness, coverage, node, now)?;
                self.launched += 1;
            }
            return Ok(());
        }

        if action == 4 {
            let busy_nodes: Vec<usize> = (0..harness.peers.len())
                .filter(|&node| {
                    harness.node_available(node)
                        && self.protected_node != Some(node)
                        && !self
                            .active
                            .iter()
                            .any(|active| active.target == Target::Node(node))
                        && !self
                            .protected_open
                            .is_some_and(|(a, b)| node == a || node == b)
                        && node_has_active_traffic(harness, node)
                })
                .collect();
            if let Some(node) = busy_nodes.into_iter().choose(&mut self.rng) {
                let delay_ms = self.rng.random_range(25..=65);
                let length = delay_ms * 3;
                harness.note(format_args!(
                    "chaos mailbox {} delay={delay_ms}ms duration={length}ms",
                    NAMES[node]
                ));
                coverage.arm("chaos:mailbox");
                let injection = Fault::Mailbox {
                    target: MailboxTarget::Network(node),
                    delay: Duration::from_millis(delay_ms),
                }
                .inject(harness)?;
                self.active.push(Active {
                    target: Target::Node(node),
                    ends: now + Duration::from_millis(length),
                    fault: injection,
                    label: "mailbox",
                });
                self.launched += 1;
                return Ok(());
            }
        }

        let links = harness
            .links
            .keys()
            .copied()
            .filter(|&(a, b)| {
                a < b
                    && harness.link(a, b)
                    && self.protected_open != Some((a, b))
                    && !self
                        .active
                        .iter()
                        .any(|window| window.target == Target::Link(a, b))
            })
            .collect::<Vec<_>>();
        let active_links: Vec<_> = links
            .iter()
            .copied()
            .filter(|&(a, b)| link_has_active_traffic(harness, a, b))
            .collect();
        let chosen = if action == 3 && !active_links.is_empty() {
            active_links.into_iter().choose(&mut self.rng)
        } else {
            links.into_iter().choose(&mut self.rng)
        };
        let Some((a, b)) = chosen else {
            return Ok(());
        };
        let (from, to) = if self.rng.random() { (a, b) } else { (b, a) };
        let delay = self.long_delay_rng.as_mut().and_then(|rng| {
            rng.random_ratio(1, 8).then(|| {
                let after = rng.random_range(0..3);
                super::sample_long_delay(rng, after)
            })
        });
        let link_busy = link_has_active_traffic(harness, a, b);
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
                    one_way: self.rng.random(),
                },
                "partition",
                self.rng.random_range(25..=120),
            ),
            (3, _) if link_busy => {
                if self.rng.random_ratio(1, 3) {
                    (
                        Fault::Tcp {
                            from,
                            to,
                            fault: TcpFault::MidFrameEof,
                            reconnect: true,
                        },
                        "tcp-midframe-eof",
                        self.rng.random_range(120..=260),
                    )
                } else {
                    (
                        Fault::DropPeerFrame {
                            from,
                            to,
                            rule: FrameLoss::After(0),
                        },
                        "drop-frame",
                        self.rng.random_range(120..=260),
                    )
                }
            }
            _ => (Fault::Disconnect(from, to), "disconnect", 15),
        };
        harness.note(format_args!(
            "chaos {label} {}->{} duration={length}ms",
            NAMES[from], NAMES[to]
        ));
        coverage.arm(format!("chaos:{label}"));
        self.active.push(Active {
            target: Target::Link(a, b),
            ends: now + Duration::from_millis(length),
            fault: fault.inject(harness)?,
            label,
        });
        self.launched += 1;
        Ok(())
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
        harness.note(format_args!(
            "chaos crash {} generation={generation} duration={length}ms relay={}",
            NAMES[node],
            self.relays.contains(&node)
        ));
        coverage.arm("chaos:crash");
        self.active.push(Active {
            target: Target::Node(node),
            ends: now + Duration::from_millis(length),
            fault: Fault::Crash(node).inject(harness)?,
            label: "crash",
        });
        Ok(())
    }

    fn launch_storage_fault(
        &mut self,
        harness: &mut Harness,
        coverage: &crate::oracle::CoverageTracker,
        now: Duration,
    ) -> Result<bool> {
        let candidates: Vec<usize> = (0..harness.peers.len())
            .filter(|&node| {
                harness.node_available(node)
                    && self.protected_node != Some(node)
                    && !self.cuts.iter().any(|cut| cut.node == node)
                    && !self
                        .active
                        .iter()
                        .any(|active| active.target == Target::Node(node))
                    && !self
                        .protected_open
                        .is_some_and(|(a, b)| node == a || node == b)
                    && node_has_active_traffic(harness, node)
            })
            .collect();
        let Some(rng) = self.storage_chaos_rng.as_mut() else {
            return Ok(false);
        };
        let Some(node) = candidates.into_iter().choose(rng) else {
            return Ok(false);
        };
        let has_ext_tower = harness
            .watchtowers
            .as_ref()
            .and_then(|towers| towers.get(node))
            .is_some_and(|tower| tower.mode == TowerMode::External && *tower.enabled.borrow());
        if has_ext_tower && node_has_inflight_tlc(harness, node) && rng.random_ratio(1, 3) {
            if rng.random_bool(0.5) && node < harness.watchtower_disks.len() {
                let length = rng.random_range(120..=260);
                harness.note(format_args!(
                    "chaos watchtower-sqlite {} Busy duration={length}ms",
                    NAMES[node]
                ));
                coverage.arm("chaos:watchtower-sqlite");
                let injection = Fault::WatchtowerSqlite {
                    node,
                    fault: DiskFault::Busy,
                }
                .inject(harness)?;
                self.active.push(Active {
                    target: Target::Node(node),
                    ends: now + Duration::from_millis(length),
                    fault: injection,
                    label: "watchtower-sqlite",
                });
                return Ok(true);
            }
            let tower_fault = match rng.random_range(0..5) {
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
                _ => TowerRpcFault::PartialFrameEof {
                    method: None,
                    once: true,
                },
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
                label: "tower-rpc",
            });
            return Ok(true);
        }
        const FAULTS: [DiskFault; 6] = [
            DiskFault::WriteIo,
            DiskFault::TornWrite,
            DiskFault::DiskFull,
            DiskFault::SyncIo,
            DiskFault::Locked,
            DiskFault::Busy,
        ];
        let disk_fault = FAULTS[rng.random_range(0..FAULTS.len())];
        let length = rng.random_range(120..=260);
        if let Some(meta_rng) = self.batch_meta_rng.as_mut() {
            if meta_rng.random_ratio(1, 2) {
                const TORN_FAULTS: [DiskFault; 4] = [
                    DiskFault::WriteIo,
                    DiskFault::TornWrite,
                    DiskFault::DiskFull,
                    DiskFault::SyncIo,
                ];
                let batch_fault = TORN_FAULTS[meta_rng.random_range(0..TORN_FAULTS.len())];
                let (label, target) = match meta_rng.random_range(0..4) {
                    0 => (
                        "sqlite-batch-invoice-status",
                        BatchTarget {
                            put_prefix: Some(vec![CKB_INVOICE_STATUS_PREFIX]),
                            delete_prefix: None,
                        },
                    ),
                    1 => {
                        let target = if meta_rng.random_bool(0.5) {
                            BatchTarget {
                                put_prefix: Some(vec![HOLD_TLC_PREFIX]),
                                delete_prefix: None,
                            }
                        } else {
                            BatchTarget {
                                put_prefix: None,
                                delete_prefix: Some(vec![HOLD_TLC_PREFIX]),
                            }
                        };
                        ("sqlite-batch-hold-tlc", target)
                    }
                    2 => (
                        "sqlite-batch-preimage",
                        BatchTarget {
                            put_prefix: Some(vec![PREIMAGE_PREFIX]),
                            delete_prefix: None,
                        },
                    ),
                    _ => (
                        "sqlite-batch-payment-session",
                        BatchTarget {
                            put_prefix: Some(vec![PAYMENT_SESSION_PREFIX]),
                            delete_prefix: None,
                        },
                    ),
                };
                harness.note(format_args!(
                    "chaos {label} {} {batch_fault:?} duration={length}ms",
                    NAMES[node]
                ));
                self.arm_sqlite_batch(
                    harness,
                    coverage,
                    node,
                    batch_fault,
                    target,
                    label,
                    now + Duration::from_millis(length),
                )?;
                return Ok(true);
            }
        }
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
                        .any(|window| window.target == Target::Link(a, b))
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
        let any_node_down = self
            .active
            .iter()
            .any(|window| matches!(window.target, Target::Node(_)));
        let bidirectional_busy =
            !any_node_down && link_has_bidirectional_tlc_traffic(harness, a, b);
        let online_channel = find_online_channel(harness, from, to);
        let reconnect_matcher = if online_channel.is_some() {
            FrameMatcher::kind(FrameKindFilter::ReestablishChannelV2)
        } else {
            FrameMatcher::any()
        };
        let choice = rng.random_range(0..4);

        let mut reset_after_arm = false;
        let (fault, label, length): (Fault, &'static str, u64) = match choice {
            0 => {
                let delay_ms = rng.random_range(25..=250);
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
                            out_of_order: true,
                            persistent: false,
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

fn find_inflight_relay_hop(harness: &Harness) -> Option<(usize, Hash256)> {
    for node in 0..harness.peers.len() {
        if !harness.node_available(node) {
            continue;
        }
        let Ok(store) = harness.store(node) else {
            continue;
        };
        let mut states = store.get_all_channel_states();
        states.sort_by_key(|state| state.id);
        for state in states {
            let has_active_forwarded = state
                .tlc_state
                .offered_tlcs
                .tlcs
                .iter()
                .any(|tlc| tlc.forwarding_tlc.is_some() && tlc.removed_reason.is_none());
            if has_active_forwarded {
                return Some((node, state.id));
            }
        }
    }
    None
}

fn find_inflight_tlc_channel(harness: &Harness) -> Option<(usize, Hash256)> {
    for node in 0..harness.peers.len() {
        if !harness.node_available(node) {
            continue;
        }
        let Ok(store) = harness.store(node) else {
            continue;
        };
        let mut states = store.get_all_channel_states();
        states.sort_by_key(|state| state.id);
        for state in states {
            if matches!(state.state, fnn::fiber::ChannelState::ChannelReady)
                && state.any_tlc_pending()
            {
                return Some((node, state.id));
            }
        }
    }
    None
}

fn find_inflight_unapplied_inbound_add_channel(harness: &Harness) -> Option<(usize, Hash256)> {
    for node in 0..harness.peers.len() {
        if !harness.node_available(node) {
            continue;
        }
        let Ok(store) = harness.store(node) else {
            continue;
        };
        let mut states = store.get_all_channel_states();
        states.sort_by_key(|state| state.id);
        for state in states {
            if matches!(state.state, fnn::fiber::ChannelState::ChannelReady)
                && state.tlc_state.received_tlcs.tlcs.iter().any(|tlc| {
                    tlc.removed_reason.is_none()
                        && !tlc.applied_flags.contains(fnn::fiber::AppliedFlags::ADD)
                })
            {
                return Some((node, state.id));
            }
        }
    }
    None
}

fn find_inflight_payer_hop(harness: &Harness) -> Option<(usize, Hash256)> {
    for node in 0..harness.peers.len() {
        if !harness.node_available(node) {
            continue;
        }
        let Ok(store) = harness.store(node) else {
            continue;
        };
        let mut states = store.get_all_channel_states();
        states.sort_by_key(|state| state.id);
        for state in states {
            let has_active_payer = state.tlc_state.offered_tlcs.tlcs.iter().any(|tlc| {
                tlc.attempt_id.is_some()
                    && tlc.forwarding_tlc.is_none()
                    && tlc.removed_reason.is_none()
            });
            if has_active_payer {
                return Some((node, state.id));
            }
        }
    }
    None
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
    store.get_all_channel_states().into_iter().any(|st| {
        st.any_tlc_pending()
            || st.tlc_state.waiting_ack
            || !matches!(
                st.state,
                fnn::fiber::ChannelState::ChannelReady | fnn::fiber::ChannelState::Closed(_)
            )
    })
}

fn node_has_inflight_tlc(harness: &Harness, node: usize) -> bool {
    let Ok(store) = harness.store(node) else {
        return false;
    };
    store.get_all_channel_states().into_iter().any(|st| {
        matches!(st.state, fnn::fiber::ChannelState::ChannelReady)
            && (st.any_tlc_pending() || st.tlc_state.waiting_ack)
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
    rng: &mut StdRng,
    channel_id: Hash256,
    nonce_json: &Value,
) -> Result<Vec<InjectedWireAction>> {
    let count = rng.random_range(4..=8);
    let now_ms = fnn::now_timestamp_as_millis_u64();
    let mut actions = Vec::with_capacity(count);
    for idx in 0..count {
        let frame = match rng.random_range(0..6) {
            // Zero-amount AddTlc.
            0 => FiberMessage::add_tlc(AddTlc {
                channel_id,
                tlc_id: 90_000 + rng.random_range(0..10_000),
                amount: 0,
                payment_hash: Hash256::from(rng.random::<[u8; 32]>()),
                expiry: now_ms.saturating_add(3_600_000),
                hash_algorithm: HashAlgorithm::CkbHash,
                onion_packet: None,
            }),
            // Expired AddTlc.
            1 => FiberMessage::add_tlc(AddTlc {
                channel_id,
                tlc_id: 100_000 + rng.random_range(0..10_000),
                amount: 100_000_000,
                payment_hash: Hash256::from(rng.random::<[u8; 32]>()),
                expiry: 1,
                hash_algorithm: HashAlgorithm::CkbHash,
                onion_packet: None,
            }),
            // Nonexistent-id RemoveTlc.
            2 => FiberMessage::remove_tlc(RemoveTlc {
                channel_id,
                tlc_id: 900_000 + rng.random_range(0..10_000),
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: Hash256::from(rng.random::<[u8; 32]>()),
                }),
            }),
            // Bogus commitment_number CommitmentSignedV2.
            3 => {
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
            // Unsolicited ClosingSignedV2.
            4 => {
                let sig_bytes = [0x22u8; 32];
                let unsolicited_close: ClosingSignedV2 = serde_json::from_value(json!({
                    "channel_id": channel_id,
                    "partial_signature": sig_bytes,
                }))?;
                FiberMessage::closing_signed_v2(unsolicited_close)
            }
            // Unsolicited ReestablishChannelV2.
            _ => {
                let unsolicited_reestablish: ReestablishChannelV2 =
                    serde_json::from_value(json!({
                        "channel_id": channel_id,
                        "next_commitment_number": 99_000u64 + idx as u64,
                        "next_ack_number": 99_000u64 + idx as u64,
                        "next_local_commitment_nonce": nonce_json.clone(),
                    }))?;
                FiberMessage::reestablish_channel_v2(unsolicited_reestablish)
            }
        };
        actions.push(InjectedWireAction::SendFrame(frame));
    }
    Ok(actions)
}

fn blocks_open(target: Target, a: usize, b: usize) -> bool {
    target == Target::Link(a.min(b), a.max(b))
        || target == Target::Node(a)
        || target == Target::Node(b)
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
