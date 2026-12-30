use std::{cell::RefCell, time::Duration};

use anyhow::{Context, Result};
use fnn::fiber::Hash256;
use fnn::simulation::{
    pause_before_commitment_ack, pause_before_forwarding_fulfill, slow_mailbox, CommitmentPause,
    MailboxDelay,
};
use ractor::ActorCell;

use crate::chain_fault::{ChainEndpoint, ChainFault};
use crate::host::{
    AdversarialDelayRule, BlackholeRule, CorruptBytesMode, CorruptBytesRule, DuplicateRule,
    FrameDelay, FrameLoss, FrameMatcher, InjectedWireAction, LinkControl, TcpFault,
};
use crate::sqlite_vfs::{BatchTarget, DiskFault};
use crate::tower::TowerRpcFault;

use crate::harness::Harness;

pub(in crate::scenario) enum Fault {
    Crash(usize),
    Partition {
        from: usize,
        to: usize,
        one_way: bool,
    },
    Chain {
        node: usize,
        request: Option<(ChainEndpoint, &'static str)>,
        fault: ChainFault,
    },
    WatchtowerChain {
        node: usize,
        request: Option<(ChainEndpoint, &'static str)>,
        fault: ChainFault,
    },
    Sqlite {
        node: usize,
        fault: DiskFault,
        batch: Option<BatchTarget>,
    },
    WatchtowerSqlite {
        node: usize,
        fault: DiskFault,
        batch: Option<BatchTarget>,
    },
    TowerRpc {
        node: usize,
        fault: TowerRpcFault,
    },
    TowerPartition {
        node: usize,
        one_way: bool,
    },
    Tcp {
        from: usize,
        to: usize,
        fault: TcpFault,
        reconnect: bool,
    },
    DelayPeerFrame {
        from: usize,
        to: usize,
        rule: FrameDelay,
    },
    DropPeerFrame {
        from: usize,
        to: usize,
        rule: FrameLoss,
    },
    Disconnect(usize, usize),
    Writer {
        from: usize,
        to: usize,
    },
    Mailbox {
        target: MailboxTarget,
        delay: Duration,
    },
    ProtocolPause {
        node: usize,
        channel: Hash256,
        point: ProtocolPoint,
        preceding_hits: usize,
    },
    #[allow(dead_code)]
    BlackholePeer {
        from: usize,
        to: usize,
        matcher: FrameMatcher,
    },
    #[allow(dead_code)]
    DuplicatePeerFrame {
        from: usize,
        to: usize,
        matcher: FrameMatcher,
        copies: usize,
        max_triggers: Option<usize>,
    },
    #[allow(dead_code)]
    AdversarialDelayPeerFrame {
        from: usize,
        to: usize,
        rule: AdversarialDelayRule,
    },
    #[allow(dead_code)]
    FloodWire {
        from: usize,
        to: usize,
        actions: Vec<InjectedWireAction>,
        allow_malformed_disconnect: bool,
    },
    GossipLink {
        from: usize,
        to: usize,
        fault: crate::host::GossipLinkFault,
    },
    TcpChunking {
        from: usize,
        to: usize,
        chunk_size: usize,
    },
    IdleTimeout {
        from: usize,
        to: usize,
        timeout: Duration,
    },
    /// Directed link gray stall: keep TCP alive, buffer outbound frames up to `CLOG_QUEUE_LIMIT`
    /// (dropping overflow), and burst queued frames when unclogged.
    ClogLink {
        from: usize,
        to: usize,
        duration: Duration,
    },
    /// Live-frame wire byte corruption (bitflip/zero/shuffle) verifying peer rejects cleanly.
    CorruptWireBytes {
        from: usize,
        to: usize,
        mode: CorruptBytesMode,
        seed: u64,
    },
    /// Full-node freeze (`SIGSTOP`/GC/VM live-migration analog): pause peer/gossip delivery,
    /// actor mailbox, and watchtower forwarding WITHOUT closing TCP connections while virtual
    /// time and CKB height keep advancing.
    FreezeNode {
        node: usize,
        duration: Duration,
    },
    /// Strict one-way link-level asymmetric partition: drop all outbound Fiber & gossip frames
    /// in direction `from -> to` while leaving `to -> from` completely open and deliverable.
    AsymmetricPartition {
        from: usize,
        to: usize,
    },
    /// Generic protocol frame replay: deterministically pick a historical frame from `(from, to)`'s
    /// bounded ring buffer via `SimPrng` and re-inject it onto the wire.
    FrameReplay {
        from: usize,
        to: usize,
        seed: u64,
    },
    /// Seed-driven WAL torn write on a node's SQLite VFS (partial WAL header/frame truncation
    /// followed by `SQLITE_IOERR_WRITE` and preserved torn tail across power loss).
    WalTornWrite {
        node: usize,
        seed: u64,
    },
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug)]
pub(in crate::scenario) enum ProtocolPoint {
    CommitmentAck,
    ForwardFulfill,
    ChannelFulfillPersistedBeforePaymentNotify,
    AttemptPreimagePersistedBeforeSession,
    PaymentSuccessPersistedBeforeRemoveAck,
    FundingPersisted,
    ChannelIdRewritten,
    RemoveConfirmedBeforeRelay,
    PeerFailRecordedBeforeAck,
    InvoiceMarkedReceived,
    LspDispatching,
    LspSettlingUpstream,
    LspInvoiceRegistered,
    ForwardRemoveFail,
    ClosingSignedPersisted,
    CommitmentSignedPersisted,
    ForceCloseBroadcastBeforePersist,
    ShutdownPersistedBeforeSend,
    CoopCloseBroadcastBeforePersist,
    ReestablishBeforePersist,
    WatchtowerTxSent,
    LspDispatchBeforeInFlight,
    InvoiceCancelledBeforeLspNotify,
    HoldTlcSettledBeforeRelay,
    OpenTenantChannelSplitWrite,
    InboundCommittedBeforeApplyAdd,
    FundingAbortDeletedBeforeWatchtowerNotify,
}

pub(in crate::scenario) enum MailboxTarget {
    Network(usize),
    Actor(ActorCell),
}

#[allow(clippy::large_enum_variant)]
pub(in crate::scenario) enum Injection {
    Crash(usize),
    Partition {
        from: usize,
        to: usize,
        one_way: bool,
    },
    Chain {
        node: usize,
        first_hit: usize,
        request: Option<(ChainEndpoint, &'static str)>,
        fault: ChainFault,
    },
    WatchtowerChain {
        node: usize,
        first_hit: usize,
        request: Option<(ChainEndpoint, &'static str)>,
        fault: ChainFault,
    },
    Sqlite {
        node: usize,
        fault: DiskFault,
    },
    WatchtowerSqlite {
        node: usize,
        fault: DiskFault,
    },
    TowerRpc {
        node: usize,
        previously_hit: u64,
    },
    TowerPartition {
        node: usize,
        one_way: bool,
    },
    Tcp {
        control: LinkControl,
        fault: TcpFault,
    },
    DelayPeerFrame {
        control: LinkControl,
        previously_delayed: u64,
    },
    DropPeerFrame {
        control: LinkControl,
        previously_dropped: u64,
        from: usize,
        to: usize,
    },
    Disconnect,
    Writer {
        control: LinkControl,
        previously_blocked: u64,
    },
    Mailbox(MailboxDelay),
    ProtocolPause(RefCell<CommitmentPause>),
    #[allow(dead_code)]
    BlackholePeer {
        control: LinkControl,
        previously_blackholed: u64,
    },
    #[allow(dead_code)]
    DuplicatePeerFrame {
        control: LinkControl,
        previously_duplicated: u64,
    },
    #[allow(dead_code)]
    AdversarialDelayPeerFrame {
        control: LinkControl,
        previously_delayed: u64,
        out_of_order: bool,
    },
    #[allow(dead_code)]
    FloodWire {
        sender: LinkControl,
        receiver: LinkControl,
        previously_sent: u64,
        previously_malformed: u64,
        allow_malformed_disconnect: bool,
    },
    GossipLink {
        control: LinkControl,
        previously_hit: u64,
    },
    TcpChunking {
        control: LinkControl,
        previously_chunked: u64,
    },
    IdleTimeout {
        control: LinkControl,
        previously_disconnected: u64,
    },
    ClogLink {
        control: LinkControl,
        previously_clogged: u64,
        previously_dropped: u64,
        from: usize,
        to: usize,
    },
    CorruptWireBytes {
        sender: LinkControl,
        receiver: LinkControl,
        previously_corrupted: u64,
        previously_malformed: u64,
    },
    FreezeNode {
        node: usize,
        mailbox: Option<MailboxDelay>,
        previously_paused: u64,
    },
    AsymmetricPartition {
        control: LinkControl,
        previously_dropped: u64,
        from: usize,
        to: usize,
    },
    FrameReplay {
        control: LinkControl,
        previously_replayed: u64,
    },
    WalTornWrite {
        node: usize,
    },
}

impl Fault {
    pub(in crate::scenario) fn inject(&self, harness: &mut Harness) -> Result<Injection> {
        Ok(match *self {
            Self::Crash(node) => {
                harness.crash(node);
                Injection::Crash(node)
            }
            Self::Partition { from, to, one_way } => {
                harness.partition(from, to, one_way);
                Injection::Partition { from, to, one_way }
            }
            Self::Chain {
                node,
                request,
                fault,
            } => {
                let access = &harness.chain_access[node];
                let first_hit = harness.chain_hits[node].len();
                match request {
                    Some((endpoint, name)) => access.set_for(endpoint, name, fault),
                    None => access.set(fault),
                }
                Injection::Chain {
                    node,
                    first_hit,
                    request,
                    fault,
                }
            }
            Self::WatchtowerChain {
                node,
                request,
                fault,
            } => {
                let server_idx = harness
                    .watchtowers
                    .as_ref()
                    .and_then(|towers| towers.get(node))
                    .map_or(node, |tower| tower.server_index());
                let first_hit = harness.tower_hits.get(server_idx).map_or(0, Vec::len);
                if let Some(tower) = harness
                    .watchtowers
                    .as_ref()
                    .and_then(|towers| towers.get(server_idx))
                {
                    match request {
                        Some((endpoint, name)) => tower.access.set_for(endpoint, name, fault),
                        None => tower.access.set(fault),
                    }
                    if let Some(actor) = tower.actor.borrow().clone() {
                        let _ = crate::host::send(
                            &actor,
                            fnn::watchtower::WatchtowerMessage::PeriodicCheck,
                        );
                    }
                }
                Injection::WatchtowerChain {
                    node: server_idx,
                    first_hit,
                    request,
                    fault,
                }
            }
            Self::Sqlite {
                node,
                fault,
                ref batch,
            } => {
                match batch {
                    Some(target) => harness.disks[node].arm_batch(fault, target.clone()),
                    None => harness.disks[node].arm(fault),
                }
                Injection::Sqlite { node, fault }
            }
            Self::WatchtowerSqlite {
                node,
                fault,
                ref batch,
            } => {
                match batch {
                    Some(target) => harness.watchtower_disks[node].arm_batch(fault, target.clone()),
                    None => harness.watchtower_disks[node].arm(fault),
                }
                Injection::WatchtowerSqlite { node, fault }
            }
            Self::TowerRpc { node, ref fault } => {
                let tower = &harness
                    .watchtowers
                    .as_ref()
                    .context("watchtower controls")?[node];
                let previously_hit = tower.rpc.hits();
                tower.rpc.set_fault(Some(fault.clone()));
                Injection::TowerRpc {
                    node,
                    previously_hit,
                }
            }
            Self::TowerPartition { node, one_way } => {
                harness.set_tower_partition(node, one_way, true)?;
                Injection::TowerPartition { node, one_way }
            }
            Self::Tcp {
                from,
                to,
                fault,
                reconnect,
            } => {
                let control = harness.links[&(from, to)].clone();
                control.arm(fault);
                if reconnect {
                    harness.reset_link(from, to);
                }
                Injection::Tcp { control, fault }
            }
            Self::DelayPeerFrame { from, to, rule } => {
                let control = harness.links[&(from, to)].clone();
                let previously_delayed = control.delayed_frames();
                control.set_frame_delay(Some(rule));
                Injection::DelayPeerFrame {
                    control,
                    previously_delayed,
                }
            }
            Self::DropPeerFrame { from, to, rule } => {
                // The receiver owns the read loop for this direction.
                let control = harness.links[&(to, from)].clone();
                let previously_dropped = control.dropped_frames();
                control.set_frame_loss(Some(rule));
                Injection::DropPeerFrame {
                    control,
                    previously_dropped,
                    from,
                    to,
                }
            }
            Self::Disconnect(from, to) => {
                harness.reset_link(from, to);
                Injection::Disconnect
            }
            Self::Writer { from, to } => {
                let control = harness.links[&(from, to)].clone();
                let previously_blocked = control.blocked();
                control.pause_writer(true);
                Injection::Writer {
                    control,
                    previously_blocked,
                }
            }
            Self::Mailbox { ref target, delay } => {
                let cell = match target {
                    MailboxTarget::Network(node) => harness.nodes.borrow()[*node]
                        .node
                        .as_ref()
                        .context("mailbox target offline")?
                        .actor
                        .get_cell(),
                    MailboxTarget::Actor(cell) => cell.clone(),
                };
                Injection::Mailbox(slow_mailbox(&cell, delay))
            }
            Self::ProtocolPause {
                node,
                channel,
                ref point,
                preceding_hits,
            } => {
                let peer = harness.peers[node];
                let pause = match point {
                    ProtocolPoint::CommitmentAck => {
                        pause_before_commitment_ack(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::ForwardFulfill => {
                        pause_before_forwarding_fulfill(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::ChannelFulfillPersistedBeforePaymentNotify => {
                        fnn::simulation::pause_after_channel_fulfill_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::AttemptPreimagePersistedBeforeSession => {
                        fnn::simulation::pause_after_attempt_preimage_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::PaymentSuccessPersistedBeforeRemoveAck => {
                        fnn::simulation::pause_after_payment_success_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::FundingPersisted => {
                        fnn::simulation::pause_after_funding_state(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::ChannelIdRewritten => {
                        fnn::simulation::pause_after_channel_id_rewrite(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::RemoveConfirmedBeforeRelay => {
                        fnn::simulation::pause_after_remove_confirmed(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::PeerFailRecordedBeforeAck => {
                        fnn::simulation::pause_after_peer_fail_recorded(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::InvoiceMarkedReceived => {
                        fnn::simulation::pause_after_invoice_marked_received(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::LspDispatching => {
                        fnn::simulation::pause_after_lsp_dispatching(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::LspSettlingUpstream => {
                        fnn::simulation::pause_before_lsp_settling_upstream(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::LspInvoiceRegistered => {
                        fnn::simulation::pause_after_lsp_invoice_registered(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::ForwardRemoveFail => {
                        fnn::simulation::pause_before_forwarding_fail(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::ClosingSignedPersisted => {
                        fnn::simulation::pause_after_closing_signed_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::CommitmentSignedPersisted => {
                        fnn::simulation::pause_after_commitment_signed_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::ForceCloseBroadcastBeforePersist => {
                        fnn::simulation::pause_after_force_close_broadcast(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::ShutdownPersistedBeforeSend => {
                        fnn::simulation::pause_after_shutdown_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::CoopCloseBroadcastBeforePersist => {
                        fnn::simulation::pause_after_coop_close_broadcast(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::ReestablishBeforePersist => {
                        fnn::simulation::pause_after_reestablish_sent(peer, channel, preceding_hits)
                    }
                    ProtocolPoint::WatchtowerTxSent => {
                        fnn::simulation::pause_after_watchtower_tx_sent(channel, preceding_hits)
                    }
                    ProtocolPoint::LspDispatchBeforeInFlight => {
                        fnn::simulation::pause_after_lsp_dispatch_before_inflight(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::InvoiceCancelledBeforeLspNotify => {
                        fnn::simulation::pause_after_invoice_cancelled_before_lsp_notify(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::HoldTlcSettledBeforeRelay => {
                        fnn::simulation::pause_after_hold_tlc_settled_before_relay(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::OpenTenantChannelSplitWrite => {
                        fnn::simulation::pause_after_tenant_opening_persisted(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::InboundCommittedBeforeApplyAdd => {
                        fnn::simulation::pause_after_inbound_committed_before_apply_add(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                    ProtocolPoint::FundingAbortDeletedBeforeWatchtowerNotify => {
                        fnn::simulation::pause_after_funding_abort_deleted_before_watchtower_notify(
                            peer,
                            channel,
                            preceding_hits,
                        )
                    }
                };
                Injection::ProtocolPause(RefCell::new(pause))
            }
            Self::BlackholePeer { from, to, matcher } => {
                // Persistent drop on the receiver's read loop while TCP stays open.
                let control = harness.links[&(to, from)].clone();
                let previously_blackholed = control.blackholed_frames();
                control.set_blackhole(Some(BlackholeRule { matcher }));
                Injection::BlackholePeer {
                    control,
                    previously_blackholed,
                }
            }
            Self::DuplicatePeerFrame {
                from,
                to,
                matcher,
                copies,
                max_triggers,
            } => {
                let control = harness.links[&(from, to)].clone();
                let previously_duplicated = control.duplicated_frames();
                control.set_duplicate(Some(DuplicateRule {
                    matcher,
                    copies,
                    remaining: max_triggers,
                }));
                Injection::DuplicatePeerFrame {
                    control,
                    previously_duplicated,
                }
            }
            Self::AdversarialDelayPeerFrame { from, to, rule } => {
                let control = if rule.out_of_order {
                    harness.links[&(to, from)].clone()
                } else {
                    harness.links[&(from, to)].clone()
                };
                let previously_delayed = control.adv_delayed_frames();
                if rule.out_of_order {
                    control.set_adv_delay_rx(Some(rule));
                } else {
                    control.set_adv_delay_tx(Some(rule));
                }
                Injection::AdversarialDelayPeerFrame {
                    control,
                    previously_delayed,
                    out_of_order: rule.out_of_order,
                }
            }
            Self::GossipLink { from, to, fault } => {
                let control = harness.links[&(from, to)].clone();
                let previously_hit = control.gossip_fault_hits();
                let is_blackhole = matches!(fault, crate::host::GossipLinkFault::Blackhole);
                control.set_gossip_fault(Some(fault));
                if !is_blackhole {
                    control.reset_gossip();
                    if let Some(rev) = harness.links.get(&(to, from)) {
                        rev.reset_gossip();
                    }
                }
                Injection::GossipLink {
                    control,
                    previously_hit,
                }
            }
            Self::TcpChunking {
                from,
                to,
                chunk_size,
            } => {
                let control = harness.links[&(from, to)].clone();
                let previously_chunked = control.chunked_frames();
                control.set_chunk_size(Some(chunk_size));
                Injection::TcpChunking {
                    control,
                    previously_chunked,
                }
            }
            Self::IdleTimeout { from, to, timeout } => {
                let control = harness.links[&(from, to)].clone();
                let previously_disconnected = control.idle_disconnects();
                control.set_idle_timeout(Some(timeout));
                Injection::IdleTimeout {
                    control,
                    previously_disconnected,
                }
            }
            Self::ClogLink { from, to, duration } => {
                let control = harness.links[&(from, to)].clone();
                let previously_clogged = control.clogged_frames();
                let previously_dropped = control.clog_dropped_frames();
                control.set_clogged_until(Some(harness.elapsed() + duration));
                Injection::ClogLink {
                    control,
                    previously_clogged,
                    previously_dropped,
                    from,
                    to,
                }
            }
            Self::CorruptWireBytes {
                from,
                to,
                mode,
                seed,
            } => {
                let sender = harness.links[&(from, to)].clone();
                let receiver = harness.links[&(to, from)].clone();
                let previously_corrupted = sender.corrupted_frames();
                let previously_malformed = receiver.malformed_disconnects();
                receiver.set_allow_malformed_disconnect(true);
                sender.set_corrupt_bytes(Some(CorruptBytesRule {
                    mode,
                    seed,
                    remaining: 1,
                }));
                Injection::CorruptWireBytes {
                    sender,
                    receiver,
                    previously_corrupted,
                    previously_malformed,
                }
            }
            Self::FreezeNode { node, duration } => {
                let previously_paused =
                    harness.node_freeze_pauses[node].load(std::sync::atomic::Ordering::Relaxed);
                harness.set_node_frozen(node, true);
                let mailbox = harness.nodes.borrow()[node]
                    .node
                    .as_ref()
                    .map(|live| slow_mailbox(&live.actor.get_cell(), duration));
                Injection::FreezeNode {
                    node,
                    mailbox,
                    previously_paused,
                }
            }
            Self::AsymmetricPartition { from, to } => {
                let control = harness.links[&(from, to)].clone();
                let previously_dropped = control.asymmetric_dropped_frames();
                control.asymmetric_partition();
                Injection::AsymmetricPartition {
                    control,
                    previously_dropped,
                    from,
                    to,
                }
            }
            Self::FrameReplay { from, to, seed } => {
                let control = harness.links[&(from, to)].clone();
                let previously_replayed = control.replayed_frames();
                let mut prng = crate::prng::SimPrng::from_seed(seed).fork("frame_replay");
                let _ = control.replay_historical_frame(&mut prng);
                Injection::FrameReplay {
                    control,
                    previously_replayed,
                }
            }
            Self::WalTornWrite { node, seed } => {
                harness.disks[node].arm_wal_torn_write(seed);
                Injection::WalTornWrite { node }
            }
            Self::FloodWire {
                from,
                to,
                ref actions,
                allow_malformed_disconnect,
            } => {
                let sender = harness.links[&(from, to)].clone();
                let receiver = harness.links[&(to, from)].clone();
                let previously_sent = sender.injected_sent();
                let previously_malformed = receiver.malformed_disconnects();
                if allow_malformed_disconnect {
                    receiver.set_allow_malformed_disconnect(true);
                }
                sender.push_wire_actions(actions.iter().cloned());
                Injection::FloodWire {
                    sender,
                    receiver,
                    previously_sent,
                    previously_malformed,
                    allow_malformed_disconnect,
                }
            }
        })
    }
}

impl Injection {
    pub(in crate::scenario) fn hit(&self, harness: &Harness) -> bool {
        match self {
            Self::Crash(..) | Self::Partition { .. } | Self::Disconnect => true,
            Self::Chain { .. } => self.chain_hit(harness, None),
            Self::WatchtowerChain {
                node,
                first_hit,
                request,
                fault,
            } => harness.tower_hits.get(*node).is_some_and(|hits| {
                hits[*first_hit..].iter().any(|hit| {
                    hit.fault == *fault
                        && request.is_none_or(|(endpoint, name)| {
                            hit.endpoint == endpoint && hit.request == name
                        })
                })
            }),
            Self::Sqlite { node, fault } => harness.disks[*node].hit() == Some(*fault),
            Self::WatchtowerSqlite { node, fault } => {
                harness.watchtower_disks[*node].hit() == Some(*fault)
            }
            Self::TowerRpc {
                node,
                previously_hit,
            } => harness
                .watchtowers
                .as_ref()
                .and_then(|towers| towers.get(*node))
                .is_some_and(|tower| tower.rpc.hits() > *previously_hit),
            Self::TowerPartition { .. } => true,
            Self::Tcp { control, fault } => control.hit(*fault),
            Self::DelayPeerFrame {
                control,
                previously_delayed,
            } => control.delayed_frames() > *previously_delayed,
            Self::DropPeerFrame {
                control,
                previously_dropped,
                ..
            } => control.dropped_frames() > *previously_dropped,
            Self::Writer {
                control,
                previously_blocked,
            } => control.blocked() > *previously_blocked,
            Self::Mailbox(delay) => delay.hits() > 0,
            Self::ProtocolPause(pause) => pause.borrow_mut().reached(),
            Self::BlackholePeer {
                control,
                previously_blackholed,
            } => control.blackholed_frames() > *previously_blackholed,
            Self::DuplicatePeerFrame {
                control,
                previously_duplicated,
            } => control.duplicated_frames() > *previously_duplicated,
            Self::AdversarialDelayPeerFrame {
                control,
                previously_delayed,
                ..
            } => control.adv_delayed_frames() > *previously_delayed,
            Self::FloodWire {
                sender,
                receiver,
                previously_sent,
                previously_malformed,
                ..
            } => {
                sender.injected_sent() > *previously_sent
                    || receiver.malformed_disconnects() > *previously_malformed
            }
            Self::GossipLink {
                control,
                previously_hit,
            } => control.gossip_fault_hits() > *previously_hit,
            Self::TcpChunking {
                control,
                previously_chunked,
            } => control.chunked_frames() > *previously_chunked,
            Self::IdleTimeout {
                control,
                previously_disconnected,
            } => control.idle_disconnects() > *previously_disconnected,
            Self::ClogLink {
                control,
                previously_clogged,
                ..
            } => control.clogged_frames() > *previously_clogged,
            Self::CorruptWireBytes {
                sender,
                receiver,
                previously_corrupted,
                previously_malformed,
            } => {
                sender.corrupted_frames() > *previously_corrupted
                    || receiver.malformed_disconnects() > *previously_malformed
            }
            Self::FreezeNode {
                node,
                mailbox,
                previously_paused,
            } => {
                mailbox.as_ref().is_some_and(|m| m.hits() > 0)
                    || harness.node_freeze_pauses[*node].load(std::sync::atomic::Ordering::Relaxed)
                        > *previously_paused
            }
            Self::AsymmetricPartition {
                control,
                previously_dropped,
                ..
            } => control.asymmetric_dropped_frames() > *previously_dropped,
            Self::FrameReplay {
                control,
                previously_replayed,
            } => control.replayed_frames() > *previously_replayed,
            Self::WalTornWrite { node } => harness.disks[*node].hit() == Some(DiskFault::TornWrite),
        }
    }

    pub(in crate::scenario) fn chain_hit(
        &self,
        harness: &Harness,
        endpoint: Option<ChainEndpoint>,
    ) -> bool {
        let Self::Chain {
            node,
            first_hit,
            request,
            fault,
        } = self
        else {
            unreachable!("only a chain injection records chain requests");
        };
        harness.chain_hits[*node][*first_hit..].iter().any(|hit| {
            hit.fault == *fault
                && endpoint.is_none_or(|endpoint| hit.endpoint == endpoint)
                && request.is_none_or(|target| target == (hit.endpoint, hit.request))
        })
    }

    pub(in crate::scenario) fn mailbox_hits(&self) -> u64 {
        match self {
            Self::Mailbox(delay) => delay.hits(),
            _ => unreachable!("only a mailbox injection records delayed messages"),
        }
    }

    pub(in crate::scenario) fn fatal_sqlite_hit(&self, harness: &Harness) -> bool {
        match *self {
            Self::Sqlite { node, fault } => harness.disks[node].fatal_hit() == Some(fault),
            Self::WalTornWrite { node } => {
                harness.disks[node].fatal_hit() == Some(DiskFault::TornWrite)
            }
            Self::WatchtowerSqlite { node, fault } => {
                harness.watchtower_disks[node].fatal_hit() == Some(fault)
            }
            _ => false,
        }
    }

    pub(in crate::scenario) fn stop_after_sqlite_fault(self, harness: &mut Harness) {
        let node = match self {
            Self::Sqlite { node, .. } | Self::WalTornWrite { node } => node,
            _ => unreachable!("expected SQLite injection"),
        };
        assert!(self.hit(harness), "SQLite fault must hit before crashing");
        let _ = harness.disks[node].begin_power_loss();
        harness.crash(node);
        // After a real SyncIo / WriteIo / TornWrite failure mid-transaction, `MemFile::dirty`
        // holds genuine unsynced dirty WAL/DB slices; apply seeded reordered dirty-subset power
        // loss so SQLite WAL recovery exercises pre-fsync write reordering on live Swarm nodes.
        let reorder_seed = harness.step_count ^ ((node as u64 + 1).wrapping_mul(0x517C_C1B7));
        let _ = harness.disks[node].complete_power_loss_reordered(reorder_seed);
        harness.disks[node].clear();
        harness.snapshot_offline_hold_deadlines(node);
    }

    pub(in crate::scenario) fn heal(self, harness: &mut Harness) {
        match self {
            Self::Crash(node) => {
                // Preserve any active or already-delivered overlapping `SimulatedDisk` fault
                // belonging to a concurrent `Sqlite` window when Crash heals first.
                if harness.disks[node].fatal_hit().is_none()
                    && harness.disks[node].armed().is_none()
                    && harness.disks[node].hit().is_none()
                {
                    harness.disks[node].clear();
                }
                harness.restart(node);
            }
            Self::Partition { from, to, one_way } => {
                if harness.repair(from, to, one_way) {
                    harness.reset_link(from, to);
                }
            }
            Self::Chain { node, .. } => harness.chain_access[node].set(ChainFault::Healthy),
            Self::WatchtowerChain { node, .. } => {
                if let Some(tower) = harness
                    .watchtowers
                    .as_ref()
                    .and_then(|towers| towers.get(node))
                {
                    tower.access.set(ChainFault::Healthy);
                }
            }
            Self::Sqlite { node, fault } => {
                if harness.disks[node].fatal_hit() == Some(fault) {
                    self.stop_after_sqlite_fault(harness);
                    harness.restart(node);
                } else if harness.disks[node].fatal_hit().is_none() {
                    harness.disks[node].clear();
                }
            }
            Self::WatchtowerSqlite { node, fault } => {
                if harness.watchtower_disks[node].fatal_hit() == Some(fault) {
                    let _ = harness.watchtower_disks[node].begin_power_loss();
                    harness.crash_watchtower(node);
                    let _ = harness.watchtower_disks[node].complete_power_loss();
                    harness.watchtower_disks[node].clear();
                    harness.restart_watchtower(node);
                } else if harness.watchtower_disks[node].fatal_hit().is_none() {
                    harness.watchtower_disks[node].clear();
                }
            }
            Self::TowerRpc { node, .. } => {
                if let Some(tower) = harness
                    .watchtowers
                    .as_ref()
                    .and_then(|towers| towers.get(node))
                {
                    tower.rpc.set_fault(None);
                }
            }
            Self::TowerPartition { node, one_way } => {
                let _ = harness.set_tower_partition(node, one_way, false);
            }
            Self::Tcp { control, .. } => control.disarm(),
            Self::DelayPeerFrame { control, .. } => control.set_frame_delay(None),
            Self::DropPeerFrame {
                control,
                previously_dropped,
                from,
                to,
            } => {
                control.set_frame_loss(None);
                if control.dropped_frames() > previously_dropped {
                    // A lost application frame cannot be replayed by TCP.
                    harness.reset_link(from, to);
                }
            }
            Self::Disconnect => {}
            Self::Writer { control, .. } => control.pause_writer(false),
            Self::Mailbox(delay) => drop(delay),
            Self::ProtocolPause(pause) => drop(pause),
            Self::BlackholePeer { control, .. } => control.set_blackhole(None),
            Self::DuplicatePeerFrame { control, .. } => control.set_duplicate(None),
            Self::AdversarialDelayPeerFrame {
                control,
                out_of_order,
                ..
            } => {
                if out_of_order {
                    control.set_adv_delay_rx(None);
                } else {
                    control.set_adv_delay_tx(None);
                }
            }
            Self::FloodWire {
                sender,
                receiver,
                allow_malformed_disconnect,
                ..
            } => {
                sender.clear_wire_actions();
                if allow_malformed_disconnect {
                    receiver.set_allow_malformed_disconnect(false);
                }
            }
            Self::GossipLink { control, .. } => {
                control.set_gossip_fault(None);
                control.reset_gossip();
            }
            Self::TcpChunking { control, .. } => control.set_chunk_size(None),
            Self::IdleTimeout { control, .. } => control.set_idle_timeout(None),
            Self::ClogLink {
                control,
                previously_dropped,
                from,
                to,
                ..
            } => {
                control.set_clogged_until(None);
                if control.clog_dropped_frames() > previously_dropped {
                    // Dropped overflow frames over a live TCP stream require a clean reconnect
                    // so channel state resynchronizes via `ReestablishChannelV2`.
                    harness.reset_link(from, to);
                }
            }
            Self::CorruptWireBytes {
                sender,
                receiver,
                previously_corrupted,
                previously_malformed,
            } => {
                sender.set_corrupt_bytes(None);
                // If sender already emitted a corrupted frame that is still in flight under WAN
                // latency / freeze, hand off a single-use allowance to `receiver` so the late
                // frame disconnects cleanly instead of crashing the receiver host task.
                if sender.corrupted_frames() > previously_corrupted
                    && receiver.malformed_disconnects() == previously_malformed
                {
                    receiver.add_pending_malformed_frame();
                }
                receiver.set_allow_malformed_disconnect(false);
            }
            Self::FreezeNode { node, mailbox, .. } => {
                drop(mailbox);
                harness.set_node_frozen(node, false);
            }
            Self::AsymmetricPartition {
                control,
                previously_dropped,
                from,
                to,
            } => {
                control.heal_asymmetric_partition();
                if control.asymmetric_dropped_frames() > previously_dropped {
                    // Dropped application frames over a live TCP stream require a clean reconnect
                    // so channel state resynchronizes via `ReestablishChannelV2`.
                    harness.reset_link(from, to);
                }
            }
            Self::FrameReplay { .. } => {}
            Self::WalTornWrite { node } => {
                if harness.disks[node].fatal_hit() == Some(DiskFault::TornWrite) {
                    self.stop_after_sqlite_fault(harness);
                    harness.restart(node);
                } else if harness.disks[node].fatal_hit().is_none() {
                    harness.disks[node].clear();
                }
            }
        }
    }
}
