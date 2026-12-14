use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use fnn::fiber::channel::ChannelActorStateStore;
use fnn::fiber::payment::SendPaymentCommand;
use fnn::fiber::{FiberActorCommand, Hash256, HashAlgorithm, PaymentStatus, Privkey};
use fnn::invoice::{CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore};
use fnn::simulation;

use rand::seq::{IndexedRandom, IteratorRandom, SliceRandom};
use rand::{rngs::StdRng, Rng, SeedableRng};
use secp256k1::SECP256K1;

use crate::host::{TcpFault, NAMES};

use crate::scenario::faults::{
    long_delay_rng, sample_long_delay, schedule_fault_windows, Chaos, Fault, FaultProfile,
    FaultWindow,
};
use crate::scenario::funding::{BatchFault, FundingOrder, OpeningFault};
use crate::scenario::{domain_rng, RandomFaultPolicy, TICK};

use super::{
    Driver, Edge, HoldAction, HoldPlan, InWaveChaosScheduler, Kind, Ledger, Order, FUNDING_AMOUNT,
    MPP_AMOUNT, RELAY_FEE_PPM,
};

/// The seeded peer graph contains a two-path core and two peers for each added node.
pub(crate) struct Topology {
    pub(crate) links: Vec<(usize, usize)>,
    core: [usize; 4],
    nodes: usize,
}

impl Topology {
    pub(crate) fn generate(seed: u64) -> Self {
        let mut rng = StdRng::seed_from_u64(seed ^ 0x746f_706f_6c6f_6779);
        let nodes = rng.random_range(6..=NAMES.len());
        let mut labels: Vec<_> = (0..nodes).collect();
        labels.shuffle(&mut rng);
        let [a, b, c, d] = labels[..4].try_into().expect("at least four nodes");
        let mut links = vec![link(a, b), link(a, c), link(b, d), link(c, d)];
        for (index, &node) in labels.iter().enumerate().skip(4) {
            links.extend(
                labels[..index]
                    .choose_multiple(&mut rng, 2)
                    .map(|&peer| link(node, peer)),
            );
        }
        links.sort_unstable();
        Self {
            links,
            core: [a, b, c, d],
            nodes,
        }
    }

    pub(crate) fn lsp_node(&self, seed: u64) -> usize {
        // Pick one of the two diamond-core relay nodes so LSP has both inbound and outbound
        // multi-hop paths across the full 6-8 node mesh.
        self.core[domain_rng(seed, b"lsprelay").random_range(1..=2)]
    }

    fn pairs(&self, adjacent: bool) -> Vec<(usize, usize)> {
        let directed = (0..self.nodes).flat_map(|from| {
            (0..self.nodes)
                .filter(move |&to| from != to)
                .map(move |to| (from, to))
        });
        directed
            .filter(|&(from, to)| self.links.binary_search(&link(from, to)).is_ok() == adjacent)
            .collect()
    }
}

impl Driver {
    pub(in crate::scenario) fn random(
        &mut self,
        seed: u64,
        topology: &Topology,
        payments: usize,
        phases: usize,
        fault_policy: RandomFaultPolicy,
        lsp: bool,
    ) -> Result<()> {
        let mut setup = StdRng::seed_from_u64(seed ^ 0x6361_6d70_7365_7475);
        let mut workload = StdRng::seed_from_u64(seed ^ 0x6361_6d70_776f_726b);
        let mut faults = StdRng::seed_from_u64(seed ^ 0x6361_6d70_6661_756c);
        let mut invoices = StdRng::seed_from_u64(seed ^ 0x6361_6d70_696e_766f);
        let mut parallel = StdRng::seed_from_u64(seed ^ 0x7061_7261_6675_6e64);
        let links = &topology.links;
        let named_links: Vec<_> = links.iter().map(|&(a, b)| (NAMES[a], NAMES[b])).collect();
        self.runtime.note(format_args!(
            "random topology nodes={} links={named_links:?}",
            topology.nodes
        ));
        // External towers must receive commitment snapshots as channels are opened.
        for tower in self
            .runtime
            .watchtowers
            .as_ref()
            .context("watchtower controls")?
        {
            tower.enabled.send_replace(true);
        }
        let continuous = fault_policy != RandomFaultPolicy::Windows;
        if continuous {
            let fault_profile = FaultProfile::from_seed(seed);
            self.coverage
                .hit(format!("swarm_profile:{fault_profile:?}"));
            self.runtime
                .note(format_args!("swarm fault profile={fault_profile:?}"));
        }
        if fault_policy == RandomFaultPolicy::Continuous {
            let chaos = Chaos::new(seed)
                .with_swarm_funding(seed)
                .with_adversarial(seed)
                .with_storage_chaos(seed);
            self.chaos = Some(chaos);
            self.runtime.note("chaos startup starts");
            self.until("peers recover during randomized startup", |s| {
                Ok((s.runtime.elapsed() >= Duration::from_millis(100)
                    && links.iter().all(|&(a, b)| s.runtime.link(a, b)))
                .then_some(()))
            })?;
            self.runtime.note("chaos startup links recovered");
        } else {
            self.random_startup(links, &mut setup)?;
        }

        let [a, b, c, d] = topology.core;
        let core_links = [(a, b), (a, c), (b, d), (c, d)];
        let mut extra_links: Vec<_> = links
            .iter()
            .copied()
            .filter(|(a, b)| !topology.core.contains(a) || !topology.core.contains(b))
            .collect();
        extra_links.shuffle(&mut setup);
        let batch = if fault_policy == RandomFaultPolicy::Continuous && parallel.random_ratio(1, 3)
        {
            let index = parallel.random_range(0..extra_links.len());
            let (from, to) = extra_links[index];
            self.runtime.note(format_args!(
                "parallel funding selected {}-{}",
                NAMES[from], NAMES[to]
            ));
            Some((index, &mut parallel))
        } else {
            None
        };
        let mut funding_txs = BTreeSet::new();
        self.runtime.note("random funding core starts");
        let mut edges = self.random_fund(
            core_links.map(|(from, to)| (from, to, FUNDING_AMOUNT)),
            &mut funding_txs,
            None,
        )?;
        if self.chaos.is_none() {
            simulation::observe_tlc_settlements();
            let mut ledger = Ledger::new(&edges);
            for (name, orders) in [
                (
                    "random MPP baseline",
                    [
                        order(0, a, d, Kind::Mpp, MPP_AMOUNT),
                        order(0, d, a, Kind::Mpp, MPP_AMOUNT),
                    ],
                ),
                (
                    "random multihop baseline",
                    [
                        order(0, b, c, Kind::Multihop, 100_000),
                        order(0, c, b, Kind::Multihop, 100_000),
                    ],
                ),
            ] {
                let mut warmup = self.prepare_payments(orders, &mut invoices, &mut ledger)?;
                let warm = self.drive_payment_wave(name, &mut warmup, &mut [], &mut ledger)?;
                ensure!(
                    warm.peak >= 2,
                    "{name} did not exercise concurrent payments"
                );
                ledger.check_payments(self, &warmup, true)?;
            }
            ledger.check_consumed()?;
        }

        self.runtime.note("random funding expansion starts");
        let expansion = extra_links.into_iter().map(|(a, b)| {
            let (from, to) = if setup.random() { (a, b) } else { (b, a) };
            let amount = FUNDING_AMOUNT * setup.random_range(90..=100) / 100;
            (from, to, amount)
        });
        edges.extend(self.random_fund(expansion, &mut funding_txs, batch)?);
        if let Some(chaos) = self.chaos.as_mut() {
            // Let funding faults heal before host-side invoice writes and LSP bootstrap.
            chaos.stop_at(self.runtime.elapsed());
            self.until("funding chaos healed and nodes are available", |s| {
                let now = s.runtime.elapsed();
                Ok((s.chaos.as_ref().is_some_and(|chaos| chaos.quiescent(now))
                    && (0..s.runtime.peers.len()).all(|node| s.runtime.node_available(node)))
                .then_some(()))
            })?;
            simulation::observe_tlc_settlements();
        }
        // Core channels carry the settled baseline balances into the expanded mesh.
        for edge in &mut edges {
            *edge = self.opened_edge(edge.sender, edge.receiver, edge.channel, edge.fee)?;
        }
        // When LSP is enabled, register external fiber-lsp-sdk wallets and open their private
        // hosted channels BEFORE the public payment workload so LSP/tenant state also endures
        // public chaos crashes, partitions, and SQLite faults.
        let random_lsp = if lsp {
            if let Some(chaos) = self.chaos.as_mut() {
                chaos.release_cuts(&mut self.runtime);
            }
            let saved_chaos = self.chaos.take();
            let state = self.bootstrap_random_lsp(topology.nodes, continuous)?;
            self.chaos = saved_chaos;
            Some(state)
        } else {
            None
        };
        // Exercise dynamic `UpdateChannel` fee mutation + PR #1798 #15 fee-rate boundary check on
        // one live core edge before constructing the workload `Ledger` so both channel
        // announcements and ledger expectations stay in sync.
        if continuous {
            if let Some(chaos) = self.chaos.as_mut() {
                chaos.release_cuts(&mut self.runtime);
            }
            let saved_chaos = self.chaos.take();
            if let Some(edge) = edges.iter_mut().find(|edge| {
                self.runtime
                    .channel_online(edge.sender, edge.receiver, &edge.channel)
            }) {
                // Reject a fee larger than u64::MAX without applying the accompanying disable.
                let fee_before = edge.fee;
                let mut overflow_reply = self.runtime.request(edge.sender, |reply| {
                    fnn::fiber::FiberActorCommand::ControlFiberChannel(
                        fnn::fiber::channel::ChannelCommandWithId {
                            channel_id: edge.channel,
                            command: fnn::fiber::channel::ChannelCommand::Update(
                                fnn::fiber::channel::UpdateCommand {
                                    enabled: Some(false),
                                    tlc_expiry_delta: None,
                                    tlc_minimum_value: None,
                                    tlc_fee_proportional_millionths: Some(u128::from(u64::MAX) + 1),
                                },
                                reply,
                            ),
                        },
                    )
                })?;
                let overflow_res = self.until("overflow update_channel reply", |_| {
                    crate::scenario::receive(&mut overflow_reply)
                })?;
                ensure!(
                    overflow_res.is_err(),
                    "PR #1798 #15: UpdateChannel accepted tlc_fee_proportional_millionths > u64::MAX!"
                );
                let ch_after_overflow = self
                    .runtime
                    .channel(edge.sender, &edge.channel)
                    .context("missing channel after rejected overflow update")?;
                ensure!(
                    ch_after_overflow.local_tlc_info.enabled
                        && ch_after_overflow
                            .local_tlc_info
                            .tlc_fee_proportional_millionths
                            == fee_before,
                    "PR #1798 #15: rejected overflow UpdateChannel mutated channel policy (enabled={}, fee={})",
                    ch_after_overflow.local_tlc_info.enabled,
                    ch_after_overflow
                        .local_tlc_info
                        .tlc_fee_proportional_millionths
                );

                // Verify subsequent valid `disable` propagates cleanly, then re-enable with
                // `new_fee` for the Swarm payment workload.
                let disable_reply = self.runtime.request(edge.sender, |reply| {
                    fnn::fiber::FiberActorCommand::ControlFiberChannel(
                        fnn::fiber::channel::ChannelCommandWithId {
                            channel_id: edge.channel,
                            command: fnn::fiber::channel::ChannelCommand::Update(
                                fnn::fiber::channel::UpdateCommand {
                                    enabled: Some(false),
                                    tlc_expiry_delta: None,
                                    tlc_minimum_value: None,
                                    tlc_fee_proportional_millionths: None,
                                },
                                reply,
                            ),
                        },
                    )
                })?;
                self.reply("disable channel after rejected fee overflow", disable_reply)?;
                let ch_after_disable = self
                    .runtime
                    .channel(edge.sender, &edge.channel)
                    .context("missing channel after disable update")?;
                ensure!(
                    !ch_after_disable.local_tlc_info.enabled,
                    "PR #1798 #15: subsequent disable UpdateChannel did not propagate!"
                );
                self.coverage
                    .hit("chaos_update_channel_fee_overflow_rejected");

                let new_fee = edge.fee + 50;
                let reply = self.runtime.request(edge.sender, |reply| {
                    fnn::fiber::FiberActorCommand::ControlFiberChannel(
                        fnn::fiber::channel::ChannelCommandWithId {
                            channel_id: edge.channel,
                            command: fnn::fiber::channel::ChannelCommand::Update(
                                fnn::fiber::channel::UpdateCommand {
                                    enabled: Some(true),
                                    tlc_expiry_delta: None,
                                    tlc_minimum_value: None,
                                    tlc_fee_proportional_millionths: Some(new_fee),
                                },
                                reply,
                            ),
                        },
                    )
                })?;
                self.reply("update channel fee", reply)?;
                edge.fee = new_fee;
                self.coverage.hit("chaos_dynamic_update_channel");
            }
            self.chaos = saved_chaos;
        }
        let mut ledger = Ledger::new(&edges);

        let direct = topology.pairs(true);
        let multihop = topology.pairs(false);
        let direct_graph = direct.iter().copied().collect();
        let deep_multihop: Vec<_> = multihop
            .iter()
            .copied()
            .filter(|&(from, to)| {
                bfs_distance(topology.nodes, &direct_graph, from, to).is_some_and(|hops| hops >= 3)
            })
            .collect();
        let fault_probability = [25, 50, 75][faults.random_range(0..3)];
        if continuous {
            self.runtime.note(format_args!(
                "random workload payments={payments} phases={phases} fault_policy=continuous"
            ));
        } else {
            self.runtime.note(format_args!(
                "random workload payments={payments} phases={phases} fault_slot_probability={fault_probability}%"
            ));
        }
        let mut reconciled = 0;
        let mut settled = 0;
        let mut overlaps = 0;
        let mut peak = 0;
        if continuous {
            // Inject asymmetric per-node clock skew on one non-LSP node and a backward NTP step
            // while continuous payments & chaos are active, verifying TLC/reestablish safety.
            let skew_node = (0..topology.nodes)
                .find(|&n| Some(n) != self.runtime.lsp_node)
                .unwrap_or(0);
            let skew_ms = swarm_clock_skew(seed);
            self.set_node_clock_skew(skew_node, skew_ms);
            self.step_clock_backward_by(2_000);
            self.coverage.hit("chaos_per_node_clock_skew_and_ntp_step");

            let mut orders = Vec::with_capacity(payments);
            let mut start = 0;
            for phase in 0..phases {
                let count = payments / phases + usize::from(phase < payments % phases);
                self.runtime.note(format_args!(
                    "chaos wave {}/{} orders={count} starts_tick={start}",
                    phase + 1,
                    phases
                ));
                for index in 0..count {
                    let mut payment =
                        sample_order(index, &mut workload, &direct, &multihop, &deep_multihop);
                    payment.tick += start;
                    orders.push(payment);
                }
                start = orders.last().expect("nonempty wave").tick + workload.random_range(4..=12);
            }
            let mut hold_rng = StdRng::seed_from_u64(seed ^ 0x686f_6c64_7761_7665);
            let mut amountless_rng = StdRng::seed_from_u64(seed ^ 0x616d_746c_6573_7331);
            for order in &mut orders {
                // Mix ~25% amountless (`amount: None`) invoices across single-path and MPP
                // orders (both immediate and manual hold) so random seeds naturally exercise
                // payer-supplied `SendPaymentCommand::amount` under force-closes and restarts.
                if amountless_rng.random_ratio(1, 4) {
                    order.amountless = true;
                }
            }
            if fault_policy == RandomFaultPolicy::Continuous {
                for order in &mut orders {
                    // Mix ~25% manual hold invoices (Settle / Cancel / Expire) directly into
                    // the live continuous chaos wave so crashes, partitions, SQLite faults,
                    // clock skew, and PausePoints compose with hold-invoice recovery organically.
                    if hold_rng.random_ratio(1, 4) {
                        let action = match hold_rng.random_range(0..4) {
                            0..=1 => HoldAction::Settle,
                            2 => HoldAction::Cancel,
                            _ => HoldAction::Expire,
                        };
                        order.hold = Some(HoldPlan {
                            action,
                            delay_ticks: hold_rng.random_range(2..=15),
                        });
                    }
                }
                // Guarantee every default unified continuous chaos workload schedules manual hold
                // Settle, Cancel, and Expire across multiple `Kind::Direct` orders so random
                // sampling and transient in-wave partitions/crashes cannot leave zero-hit probes,
                // while preserving legacy `--no-lsp` replay seed schedules.
                if self.lsp_node().is_ok() {
                    let min_direct_per_action = if orders.len() >= 16 { 3 } else { 1 };
                    for action in [HoldAction::Settle, HoldAction::Cancel, HoldAction::Expire] {
                        let mut direct_count = orders
                            .iter()
                            .filter(|o| {
                                o.kind == Kind::Direct && o.hold.is_some_and(|h| h.action == action)
                            })
                            .count();
                        if direct_count >= min_direct_per_action {
                            continue;
                        }
                        let mut direct_candidates: Vec<usize> = orders
                            .iter()
                            .enumerate()
                            .filter_map(|(idx, o)| {
                                (o.kind == Kind::Direct && o.hold.is_none()).then_some(idx)
                            })
                            .collect();
                        direct_candidates.shuffle(&mut hold_rng);
                        for idx in direct_candidates {
                            if direct_count >= min_direct_per_action {
                                break;
                            }
                            orders[idx].hold = Some(HoldPlan {
                                action,
                                delay_ticks: hold_rng.random_range(2..=10),
                            });
                            direct_count += 1;
                        }
                        if direct_count == 0 {
                            let mut fallback: Vec<usize> = orders
                                .iter()
                                .enumerate()
                                .filter_map(|(idx, o)| o.hold.is_none().then_some(idx))
                                .collect();
                            fallback.shuffle(&mut hold_rng);
                            if let Some(&idx) = fallback.first() {
                                orders[idx].hold = Some(HoldPlan {
                                    action,
                                    delay_ticks: hold_rng.random_range(2..=10),
                                });
                            }
                        }
                    }
                }
            }
            let mut batch = self.prepare_payments(orders, &mut invoices, &mut ledger)?;
            let mut chaos = self.chaos.take().unwrap_or_else(|| {
                Chaos::new(seed)
                    .with_adversarial(seed)
                    .with_storage_chaos(seed)
            });
            let now = self.runtime.elapsed();
            let stop = now + TICK * u32::try_from(start + 20)?;
            chaos.begin_payment_wave(seed, now, stop);
            self.chaos = Some(chaos);
            self.arm_in_wave_chain_faults(seed, topology.nodes, stop);
            let mut in_wave_chaos = InWaveChaosScheduler::new(seed, &edges);
            let outcome = self.drive_payment_wave_with_chaos(
                "continuous workload",
                &mut batch,
                &mut [],
                &mut ledger,
                Some(&mut in_wave_chaos),
            );
            self.clear_in_wave_chain_faults();
            let outcome = outcome?;
            settled = ledger.check_payments(self, &batch, false)?;
            reconciled = batch.len();
            overlaps = usize::from(outcome.fault_overlapped_payment);
            peak = outcome.peak;
            self.chaos.take();
            self.clear_node_clock_skews();
            self.runtime.note("chaos recovery probes start");
        } else {
            let mut delay_rng = long_delay_rng(seed);
            let mut amountless_rng = StdRng::seed_from_u64(seed ^ 0x616d_746c_6573_7331);
            let delay_phase = delay_rng.as_mut().map(|rng| rng.random_range(0..phases));
            for phase in 0..phases {
                let count = payments / phases + usize::from(phase < payments % phases);
                let orders = (0..count).map(|index| {
                    let mut payment =
                        sample_order(index, &mut workload, &direct, &multihop, &deep_multihop);
                    if amountless_rng.random_ratio(1, 4) {
                        payment.amountless = true;
                    }
                    payment
                });
                // Disarm any leftover startup-chaos SQLite faults before the driver inserts
                // wave invoices directly into node stores on the host thread.
                for disk in &self.runtime.disks {
                    disk.clear();
                }
                let mut batch = self.prepare_payments(orders, &mut invoices, &mut ledger)?;
                let mut windows =
                    schedule_fault_windows(&mut faults, links, topology.nodes, fault_probability);
                if Some(phase) == delay_phase {
                    let rng = delay_rng.as_mut().expect("seeded delay RNG");
                    let (from, to, tick) = batch
                        .iter()
                        .map(|payment| &payment.order)
                        .filter(|order| matches!(order.kind, Kind::Direct))
                        .choose(rng)
                        .map_or_else(
                            || {
                                let &(a, b) = links.choose(rng).expect("funded topology");
                                if rng.random() {
                                    (a, b, 0)
                                } else {
                                    (b, a, 0)
                                }
                            },
                            |order| (order.from, order.to, order.tick),
                        );
                    windows.push(FaultWindow::delay_frame(
                        from,
                        to,
                        tick,
                        sample_long_delay(rng, 0),
                    ));
                }
                let name = format!("random wave {}/{}", phase + 1, phases);
                self.runtime.note(format_args!(
                    "{name} orders={count} fault_windows={}",
                    windows.len()
                ));
                let outcome = if phase == 0 {
                    let mut in_wave_chaos = InWaveChaosScheduler::new(seed, &edges);
                    self.drive_payment_wave_with_chaos(
                        &name,
                        &mut batch,
                        &mut windows,
                        &mut ledger,
                        Some(&mut in_wave_chaos),
                    )?
                } else {
                    self.drive_payment_wave(&name, &mut batch, &mut windows, &mut ledger)?
                };
                settled += ledger.check_payments(self, &batch, false)?;
                reconciled += batch.len();
                overlaps += usize::from(outcome.fault_overlapped_payment);
                peak = peak.max(outcome.peak);
            }
        }

        let mut lsp_summary = if let Some(lsp_state) = &random_lsp {
            // Drain and audit all public TLC settlements strictly before starting the LSP
            // workload so no stray public receipts are silently absorbed into LSP settlement checks.
            ledger.check_consumed()?;
            let lsp_payments = (payments / 2).clamp(6, 20);
            let summary = self.run_random_lsp_workload(
                seed,
                lsp_state,
                topology.nodes,
                lsp_payments,
                continuous,
            )?;
            // Audit hosted-channel TLC settlements and LSP<->tenant balance/commitment symmetry
            // before re-snapshotting live public edges for recovery probes.
            let lsp_settlements = simulation::take_tlc_settlements();
            crate::oracle::HostedChannelConservationOracle::audit(
                &self.runtime,
                &lsp_settlements,
                &self.coverage,
            )?;
            let mut live_edges = Vec::new();
            // Public recovery routes can use the LSP replacement channel too.
            for edge in edges.iter().chain(&summary.replacement_public_edge) {
                if self
                    .runtime
                    .channel_online(edge.sender, edge.receiver, &edge.channel)
                {
                    live_edges.push(self.opened_edge(
                        edge.sender,
                        edge.receiver,
                        edge.channel,
                        edge.fee,
                    )?);
                }
            }
            edges = live_edges;
            ledger = Ledger::new(&edges);
            Some(summary)
        } else {
            None
        };

        // Sync missed historical gossip announcements to nodes that crashed during funding
        // and advance past PaymentHistory's 60s failure-relaxation cooldown before healthy probes.
        self.runtime.sync_gossip()?;
        self.advance_clock_by(61_000);
        let probes = self.select_recovery_probes(topology, &edges);
        let mut recovery = self.prepare_payments(probes, &mut invoices, &mut ledger)?;
        if !recovery.is_empty() {
            self.drive_payment_wave("random recovery", &mut recovery, &mut [], &mut ledger)?;
            ledger.check_payments(self, &recovery, true)?;
        }
        ledger.check_consumed()?;
        let live_edges: Vec<_> = edges
            .iter()
            .filter(|edge| {
                self.runtime
                    .channel_online(edge.sender, edge.receiver, &edge.channel)
            })
            .collect();
        let edge = live_edges
            .choose(&mut faults)
            .context("no online channel for on-chain probe")?;
        let (closer, peer) = if faults.random() {
            (edge.sender, edge.receiver)
        } else {
            (edge.receiver, edge.sender)
        };
        let endpoints = if self
            .runtime
            .channel(closer, &edge.channel)
            .is_some_and(|state| state.get_local_balance() > 0)
        {
            [closer, peer]
        } else {
            [peer, closer]
        };
        self.start_watchtowers(endpoints)?;
        self.settle_held_payment(
            edge.channel,
            endpoints,
            Hash256::from(faults.random::<[u8; 32]>()),
        )?;
        if let Some(lsp_state) = &random_lsp {
            if continuous {
                let settled_onchain =
                    self.run_random_lsp_offline_force_close_probe(seed, lsp_state, topology.nodes)?;
                if let Some(summary) = &mut lsp_summary {
                    summary.self_funded_watchtower = settled_onchain;
                }
                self.run_random_lsp_tenant_isolation_and_notify_probe(
                    seed,
                    lsp_state,
                    topology.nodes,
                )?;
                // Exercise UDT multi-hop channels, relay crash recovery, and hold-invoice cancel
                // on the same seeded topology without perturbing earlier CKB RNG streams.
                let _udt = self.run_udt_multihop_workload(seed, [a, b, d], true)?;
            }
            let public_nodes: Vec<usize> = (0..topology.nodes).collect();
            self.verify_lsp_indexes(&public_nodes, &lsp_state.tenant_ids)?;
        }
        if continuous {
            let mut post_rng = StdRng::seed_from_u64(seed ^ 0x0072_6576_6965_7731);
            let mut excluded = vec![edge.channel];
            self.run_random_manual_hold_and_relay_collision(&edges, &excluded, &mut post_rng)?;
            self.run_random_abandon_channel_restart(topology.nodes, &mut post_rng)?;
            self.run_wave_opening_cut(seed)?;
            if let Some(coop_ch) =
                self.run_random_coop_close_reorg(&edges, &excluded, &mut post_rng)?
            {
                excluded.push(coop_ch);
            }
            if let Some(reorg_ch) =
                self.run_random_active_tlc_force_close_reorg(seed, &edges, &excluded)?
            {
                excluded.push(reorg_ch);
            }
            self.run_seeded_deep_two_block_reorg_settlement_probe(seed)?;
            if let Some(tramp_ch) = self.run_seeded_trampoline_force_close_reorg_probe(seed)? {
                excluded.push(tramp_ch);
            }
            if let Some(tramp_mpp_ch) =
                self.run_seeded_trampoline_mpp_force_close_reorg_probe(seed)?
            {
                excluded.push(tramp_mpp_ch);
            }
            self.run_random_double_adjacent_force_close(&edges, &excluded, &mut post_rng)?;
            self.run_random_watchtower_early_sweep_and_combined_terminal(
                &edges,
                &excluded,
                &mut post_rng,
            )?;
            self.run_random_staggered_mpp_deadline_probe(topology.core, &mut post_rng)?;
            let mut ch_hold_rng = StdRng::seed_from_u64(seed ^ 0x4348_3031_4449_4631);
            self.run_random_peer_shutdown_during_hold_tlc(topology.core, &mut ch_hold_rng)?;
            self.run_random_cross_asset_tlc_probe(topology.core, &mut ch_hold_rng)?;
            self.run_random_channel_fee_and_onion_adversarial_probe(
                &edges,
                &excluded,
                topology.core,
                &mut ch_hold_rng,
            )?;
            self.run_random_adversarial_gossip_chaos(seed)?;
            self.run_random_network_types_chaos(seed, topology, &edges)?;
            self.run_seeded_cch_chaos_probe(seed)?;
            self.run_seeded_gossip_stale_spent_chaos_probe(seed)?;
            self.run_random_stale_channel_hold_recovery_probe(&edges, seed)?;
            {
                let breach_edge;
                let breach_edges = if edges.iter().any(|edge| {
                    !excluded.contains(&edge.channel)
                        && self
                            .runtime
                            .channel_online(edge.sender, edge.receiver, &edge.channel)
                        && [edge.sender, edge.receiver].into_iter().all(|node| {
                            self.runtime
                                .channel(node, &edge.channel)
                                .is_some_and(|state| {
                                    !state.tlc_state.waiting_ack && !state.any_tlc_pending()
                                })
                        })
                        && [edge.sender, edge.receiver].into_iter().any(|node| {
                            self.runtime
                                .channel(node, &edge.channel)
                                .is_some_and(|state| state.get_local_balance() >= 100 * 100_000_000)
                        })
                }) {
                    edges.as_slice()
                } else {
                    // Probes earlier in the run can use up the idle CKB channels. The fixed
                    // fixture's A-B fallback is unavailable on some random topologies.
                    let &(from, to) = links
                        .iter()
                        .find(|&&(from, to)| self.runtime.link(from, to))
                        .context("no connected mesh link for the watchtower breach probe")?;
                    breach_edge = self.public_edge(from, to, FUNDING_AMOUNT, 0)?;
                    std::slice::from_ref(&breach_edge)
                };
                self.run_seeded_revoked_commitment_breach_probe(seed, breach_edges, &excluded)
                    .context("random watchtower breach probe")?;
            }
            self.run_random_pending_offer_eviction_probe(&edges, seed)?;
            self.run_seeded_revoked_breach_reorg_probe(seed)
                .context("random revoked breach reorg resweep probe")?;
            self.run_seeded_cch_force_close_reorg_probe(seed)?;
            self.run_seeded_cch_send_btc_force_close_reorg_probe(seed)?;
            self.run_seeded_funding_reorg_probe(seed)?;
            self.run_seeded_external_funding_input_spent_probe(seed)?;
            self.run_seeded_mutual_shutdown_race_probe(seed)?;
        }
        // Pillar 4 Global Oracles: Failed-Op Atomicity + Resource & Lifecycle invariants.
        crate::oracle::FailedOpAtomicityOracle::audit(&self.runtime, &self.coverage)?;
        let mut pending_offers_by_node = Vec::new();
        for node in 0..topology.nodes {
            if !self.runtime.node_available(node) {
                continue;
            }
            if let Ok(reply) = self
                .runtime
                .request(node, FiberActorCommand::GetPendingAcceptChannels)
            {
                if let Ok(pending) = self.reply("global oracle query pending offers", reply) {
                    pending_offers_by_node.push((node, pending));
                }
            }
        }
        let terminal_tenants =
            crate::oracle::ResourceLifecycleOracle::terminal_hosted_tenants(&self.runtime)?;
        let mut terminal_tenant_evict_errors = Vec::new();
        for tenant_id in terminal_tenants {
            if let Ok(actor) = self.runtime.lsp_actor() {
                let (tx, mut rx) = tokio::sync::oneshot::channel();
                if let Err(err) = actor.send_message(fnn::lsp::LspServiceMessage::EvictTenant(
                    tenant_id.clone(),
                    tx.into(),
                )) {
                    terminal_tenant_evict_errors.push((tenant_id, err.to_string()));
                    continue;
                }
                match self.until("global oracle evict terminal hosted tenant", |_| {
                    crate::scenario::receive(&mut rx)
                }) {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => terminal_tenant_evict_errors.push((tenant_id, err)),
                    Err(err) => terminal_tenant_evict_errors.push((tenant_id, err.to_string())),
                }
            }
        }
        crate::oracle::ResourceLifecycleOracle::audit(
            &self.runtime,
            &pending_offers_by_node,
            self.clock_ms(),
            &terminal_tenant_evict_errors,
            &self.coverage,
        )?;

        ensure!(reconciled == payments);
        let coverage_summary = self.coverage.format_summary();
        let zero_hit_summary = self.coverage.format_zero_hit_summary();
        if !coverage_summary.is_empty() {
            self.runtime
                .note(format_args!("random coverage {coverage_summary}"));
        }
        self.runtime
            .note(format_args!("random coverage_gaps {zero_hit_summary}"));
        if let Some(lsp_summary) = lsp_summary {
            self.runtime.note(format_args!(
                "random reconciled workload={reconciled} successful={settled} phases={phases} fault_overlaps={overlaps} peak_inflight={peak} recovery_probes={} lsp_payments={} lsp_succeeded={} lsp_concurrent={} lsp_cancelled={} lsp_long_offline={} lsp_crashes={} lsp_node_crashes={} lsp_sdk_faults={} lsp_token_refreshes={} lsp_closing_sigs={} lsp_duplicates={} lsp_responses_dropped={} lsp_self_funded_watchtower={}",
                recovery.len(),
                lsp_summary.payments,
                lsp_summary.succeeded,
                lsp_summary.concurrent_payments,
                lsp_summary.cancelled_invoices,
                lsp_summary.expired_long_offline,
                lsp_summary.crashes_injected,
                lsp_summary.lsp_crashes_injected,
                lsp_summary.sdk_faults_injected,
                lsp_summary.token_refreshes,
                lsp_summary.closing_sigs_applied,
                lsp_summary.duplicates_injected,
                lsp_summary.responses_dropped,
                lsp_summary.self_funded_watchtower,
            ));
        } else {
            self.runtime.note(format_args!(
                "random reconciled workload={reconciled} successful={settled} phases={phases} fault_overlaps={overlaps} peak_inflight={peak} recovery_probes={}",
                recovery.len()
            ));
        }
        Ok(())
    }

    fn random_fund(
        &mut self,
        orders: impl IntoIterator<Item = (usize, usize, u128)>,
        funding_txs: &mut BTreeSet<Hash256>,
        mut batch: Option<(usize, &mut StdRng)>,
    ) -> Result<Vec<Edge>> {
        let mut edges = Vec::new();
        for (index, (from, to, amount)) in orders.into_iter().enumerate() {
            if batch.as_ref().is_some_and(|(slot, _)| *slot == index) {
                let (_, rng) = batch.take().expect("selected parallel funding slot");
                let count = rng.random_range(2..=6);
                let victim = rng.random_range(0..count);
                let fault = match rng.random_range(0..3) {
                    0 => BatchFault::DropUpdate(victim),
                    1 => BatchFault::Chaos(victim),
                    _ => BatchFault::SlowChain {
                        index: victim,
                        ticks: rng.random_range(4..=15),
                    },
                };
                let orders = (0..count)
                    .map(|_| {
                        let (opener, acceptor) = if rng.random() { (from, to) } else { (to, from) };
                        FundingOrder {
                            opener,
                            acceptor,
                            amount: amount * rng.random_range(90..=100) / 100,
                            gap_ticks: rng.random_range(0..=2),
                        }
                    })
                    .collect();
                let funded = self.parallel_funding(orders, fault, RELAY_FEE_PPM, funding_txs)?;
                if !funded.is_empty() {
                    edges.extend(funded);
                    continue;
                }
                self.runtime.note(format_args!(
                    "parallel funding {}-{} aborted all attempts under chaos; retrying single open",
                    NAMES[from], NAMES[to]
                ));
            }
            let inject_ckb = index == 0 && self.chaos.is_none();
            let fault = if inject_ckb {
                OpeningFault::CkbOutage
            } else {
                OpeningFault::None
            };
            let edge = self
                .open_between(from, to, amount, RELAY_FEE_PPM, true, fault)
                .with_context(|| format!("opening {}-{}", NAMES[from], NAMES[to]))?;
            self.check_funded_pair(from, to, std::slice::from_ref(&edge), funding_txs)?;
            self.runtime.note(format_args!(
                "random funded {}-{} ckb_fault={inject_ckb} {}",
                NAMES[from], NAMES[to], edge.channel
            ));
            edges.push(edge);
        }
        self.step()?; // Deliver remaining channel advertisements before routing.
        Ok(edges)
    }

    fn random_startup(&mut self, links: &[(usize, usize)], setup: &mut StdRng) -> Result<()> {
        let &(from, to) = links.choose(setup).expect("non-empty topology");
        self.runtime.note(format_args!(
            "random startup arm TCP Dial {}->{}",
            NAMES[from], NAMES[to]
        ));
        let dial = Fault::Tcp {
            from,
            to,
            fault: TcpFault::Dial,
            reconnect: false,
        }
        .inject(&mut self.runtime)?;
        self.until("first boot encounters dial refusal", |s| {
            let nodes = s.runtime.nodes.borrow();
            Ok((nodes[from].node.is_some() && dial.hit(&s.runtime)).then_some(()))
        })?;
        ensure!(
            !self.runtime.link(from, to),
            "refused boot dial reported an active link"
        );
        self.runtime.note(format_args!(
            "random startup hit TCP Dial {}->{}",
            NAMES[from], NAMES[to]
        ));
        dial.heal(&mut self.runtime);
        let crash = Fault::Crash(from).inject(&mut self.runtime)?;
        for _ in 0..setup.random_range(4..=8) {
            self.step()?;
        }
        ensure!(
            self.runtime.nodes.borrow()[from].node.is_none(),
            "crashed node restarted before requested"
        );
        crash.heal(&mut self.runtime);
        self.until("every startup peer link is online", |s| {
            Ok(links
                .iter()
                .all(|&(a, b)| s.runtime.link(a, b))
                .then_some(()))
        })?;
        let nodes = self.runtime.nodes.borrow();
        ensure!(
            nodes
                .iter()
                .enumerate()
                .all(|(i, node)| node.node.is_some()
                    && node.generation == if i == from { 2 } else { 1 }),
            "unexpected node generation at end of startup"
        );
        self.runtime.note(format_args!(
            "random startup recovered {} generation 2",
            NAMES[from]
        ));
        Ok(())
    }

    fn select_recovery_probes(&self, topology: &Topology, edges: &[Edge]) -> Vec<Order> {
        const PROBE_AMOUNT: u128 = 10_000;
        const MIN_HOP_BALANCE: u128 = 20_000;
        let [a, b, c, d] = topology.core;

        let mut direct_live = BTreeSet::new();
        let mut any_online_edge = BTreeSet::new();
        for edge in edges {
            if !self
                .runtime
                .channel_online(edge.sender, edge.receiver, &edge.channel)
            {
                continue;
            }
            any_online_edge.insert((edge.sender, edge.receiver));
            any_online_edge.insert((edge.receiver, edge.sender));
            if self
                .runtime
                .channel(edge.sender, &edge.channel)
                .is_some_and(|st| st.get_local_balance() >= MIN_HOP_BALANCE)
            {
                direct_live.insert((edge.sender, edge.receiver));
            }
            if self
                .runtime
                .channel(edge.receiver, &edge.channel)
                .is_some_and(|st| st.get_local_balance() >= MIN_HOP_BALANCE)
            {
                direct_live.insert((edge.receiver, edge.sender));
            }
        }

        let mut probes = Vec::with_capacity(4);
        let mut used_direct = BTreeSet::new();
        let mut used_multihop = BTreeSet::new();

        for (from, to, kind) in [
            (a, b, Kind::Direct),
            (d, c, Kind::Direct),
            (b, c, Kind::Multihop),
            (c, b, Kind::Multihop),
        ] {
            match kind {
                Kind::Direct => {
                    if is_direct_recovery_pair(&direct_live, from, to) {
                        used_direct.insert((from, to));
                        probes.push(order(0, from, to, Kind::Direct, PROBE_AMOUNT));
                    } else if let Some(&(u, v)) = direct_live
                        .iter()
                        .find(|pair| !used_direct.contains(pair))
                        .or_else(|| direct_live.iter().next())
                    {
                        used_direct.insert((u, v));
                        self.runtime.note(format_args!(
                            "random recovery probe replaced disconnected Direct {}->{} with {}->{}",
                            NAMES[from], NAMES[to], NAMES[u], NAMES[v]
                        ));
                        probes.push(order(0, u, v, Kind::Direct, PROBE_AMOUNT));
                    } else {
                        self.runtime.note(format_args!(
                            "random recovery probe skipped disconnected Direct {}->{} (no funded live edges)",
                            NAMES[from], NAMES[to]
                        ));
                    }
                }
                Kind::Multihop => {
                    let original_ok = !any_online_edge.contains(&(from, to))
                        && bfs_distance(topology.nodes, &direct_live, from, to)
                            .is_some_and(|dist| dist >= 2);
                    if original_ok {
                        used_multihop.insert((from, to));
                        probes.push(order(0, from, to, Kind::Multihop, PROBE_AMOUNT));
                    } else {
                        let mut fallback = None;
                        let mut reuse = None;
                        for u in 0..topology.nodes {
                            for v in 0..topology.nodes {
                                if u == v || any_online_edge.contains(&(u, v)) {
                                    continue;
                                }
                                if bfs_distance(topology.nodes, &direct_live, u, v)
                                    .is_some_and(|dist| dist >= 2)
                                {
                                    if !used_multihop.contains(&(u, v)) {
                                        fallback = Some((u, v));
                                        break;
                                    } else if reuse.is_none() {
                                        reuse = Some((u, v));
                                    }
                                }
                            }
                            if fallback.is_some() {
                                break;
                            }
                        }
                        if let Some((u, v)) = fallback.or(reuse) {
                            used_multihop.insert((u, v));
                            self.runtime.note(format_args!(
                                "random recovery probe replaced disconnected Multihop {}->{} with {}->{}",
                                NAMES[from], NAMES[to], NAMES[u], NAMES[v]
                            ));
                            probes.push(order(0, u, v, Kind::Multihop, PROBE_AMOUNT));
                        } else {
                            self.runtime.note(format_args!(
                                "random recovery probe skipped disconnected Multihop {}->{} (no live multihop path)",
                                NAMES[from], NAMES[to]
                            ));
                        }
                    }
                }
                Kind::Mpp => unreachable!("recovery probes only use Direct or Multihop"),
            }
        }
        probes
    }
}

pub(super) fn is_direct_recovery_pair(
    direct_live: &BTreeSet<(usize, usize)>,
    from: usize,
    to: usize,
) -> bool {
    direct_live.contains(&(from, to))
}

pub(super) fn bfs_distance(
    nodes: usize,
    direct_live: &BTreeSet<(usize, usize)>,
    from: usize,
    to: usize,
) -> Option<usize> {
    if from == to {
        return Some(0);
    }
    let mut visited = vec![false; nodes];
    let mut queue = VecDeque::new();
    visited[from] = true;
    queue.push_back((from, 0usize));
    while let Some((node, dist)) = queue.pop_front() {
        for &(u, v) in direct_live {
            if u != node || visited[v] {
                continue;
            }
            if v == to {
                return Some(dist + 1);
            }
            visited[v] = true;
            queue.push_back((v, dist + 1));
        }
    }
    None
}

pub(super) fn swarm_clock_skew(seed: u64) -> i64 {
    if domain_rng(seed, b"clokskew").random() {
        25_000
    } else {
        -25_000
    }
}

fn sample_order(
    index: usize,
    rng: &mut StdRng,
    direct: &[(usize, usize)],
    multihop: &[(usize, usize)],
    deep_multihop: &[(usize, usize)],
) -> Order {
    let kind = [Kind::Direct, Kind::Multihop, Kind::Mpp][rng.random_range(0..3)];
    let pairs = match kind {
        Kind::Direct => direct,
        Kind::Multihop if !deep_multihop.is_empty() && rng.random_ratio(1, 4) => deep_multihop,
        Kind::Multihop | Kind::Mpp => multihop,
    };
    let &(from, to) = pairs.choose(rng).expect("both pair classes exist");
    let amount = if kind == Kind::Mpp && rng.random_ratio(1, 2) {
        MPP_AMOUNT
    } else {
        rng.random_range(100_000..1_000_000)
    };
    order(index.saturating_sub(3) * 2, from, to, kind, amount)
}

fn order(tick: usize, from: usize, to: usize, kind: Kind, amount: u128) -> Order {
    Order {
        tick,
        from,
        to,
        kind,
        amount,
        amountless: false,
        hold: None,
    }
}

impl Driver {
    /// Seeded three-path MPP recovery probe for `random --chaos`.
    ///
    /// The seed chooses which core relay carries two parallel paths, the two delayed paths, and the
    /// inter-shard clock gap. After two shards commit with distinct deadlines, the probe removes
    /// the later shard's index row to emulate a durable state produced by released pre-atomic-batch
    /// code, restarts the payee, and verifies recovery rebuilds that row without copying the first
    /// shard's older deadline.
    fn run_random_staggered_mpp_deadline_probe(
        &mut self,
        core: [usize; 4],
        rng: &mut StdRng,
    ) -> Result<()> {
        let [payer, left, right, payee] = core;
        let relays = if rng.random() {
            [left, left, right]
        } else {
            [right, right, left]
        };
        let capacity = FUNDING_AMOUNT * 10;
        let amount = capacity * 5 / 2;

        self.until("random staggered MPP core links connected", |s| {
            Ok(
                [(payer, left), (payer, right), (left, payee), (right, payee)]
                    .iter()
                    .all(|&(a, b)| s.runtime.link(a, b))
                    .then_some(()),
            )
        })?;
        let mut final_channels = Vec::with_capacity(relays.len());
        let mut probe_channels = Vec::with_capacity(relays.len() * 2);
        for relay in relays {
            let first_hop = self.public_edge(payer, relay, capacity, 0)?.channel;
            let final_hop = self.public_edge(relay, payee, capacity, 0)?.channel;
            probe_channels.push((payer, relay, first_hop));
            probe_channels.push((relay, payee, final_hop));
            final_channels.push(final_hop);
        }
        self.step()?;

        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from(rng.random::<[u8; 32]>());
        let payee_key = Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payee_pub_key(self.runtime.peers[payee].into())
            .allow_mpp(true)
            .payment_secret(payment_secret)
            .build_with_sign(|message| SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0))?;
        let invoice_string = invoice.to_string();
        let mut add_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, Some(preimage), reply)
        })?;
        self.until("random staggered MPP invoice recorded", |_| {
            crate::scenario::receive(&mut add_reply)?
                .transpose()
                .map_err(Into::into)
        })?;

        // Two routes share one relay. Keep one of those routes unblocked and delay the other
        // alongside the unique-relay route, because the peer fault registry has one active
        // blackhole slot per directed peer pair even when the channel matchers differ.
        let first = rng.random_range(0..2);
        let repeated_delayed = 1 - first;
        let (delayed_second, delayed_third) = if rng.random() {
            (repeated_delayed, 2)
        } else {
            (2, repeated_delayed)
        };
        let second_blackhole = Fault::BlackholePeer {
            from: relays[delayed_second],
            to: payee,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::AddTlc,
                final_channels[delayed_second],
            ),
        }
        .inject(&mut self.runtime)?;
        let third_blackhole = Fault::BlackholePeer {
            from: relays[delayed_third],
            to: payee,
            matcher: crate::host::FrameMatcher::channel(
                crate::host::FrameKindFilter::AddTlc,
                final_channels[delayed_third],
            ),
        }
        .inject(&mut self.runtime)?;

        self.runtime.note(format_args!(
            "random staggered-mpp-deadline {}->{} relays={:?} delayed=[{},{}]",
            NAMES[payer],
            NAMES[payee],
            relays.map(|node| NAMES[node]),
            NAMES[relays[delayed_second]],
            NAMES[relays[delayed_third]],
        ));
        let sent = self.pay(
            payer,
            SendPaymentCommand {
                invoice: Some(invoice_string),
                max_parts: Some(3),
                ..Default::default()
            },
        )?;
        ensure!(sent == payment_hash);
        let first_row = self.until("random staggered MPP first shard committed", |s| {
            let rows = s.runtime.store(payee)?.get_payment_hold_tlcs(payment_hash);
            if rows.len() == 1 {
                return Ok(rows.into_iter().next());
            }
            if s.runtime.payment_status(payer, payment_hash) == Some(PaymentStatus::Failed) {
                anyhow::bail!("staggered MPP payment failed before its first shard committed");
            }
            Ok(None)
        })?;

        let clock_gap_ms = rng.random_range(2_000..=8_000);
        self.advance_clock_by(clock_gap_ms);
        second_blackhole.heal(&mut self.runtime);
        let _ = Fault::Disconnect(relays[delayed_second], payee).inject(&mut self.runtime)?;
        let two_rows = self.until("random staggered MPP second shard committed", |s| {
            let rows = s.runtime.store(payee)?.get_payment_hold_tlcs(payment_hash);
            Ok((rows.len() == 2).then_some(rows))
        })?;
        let second_row = two_rows
            .iter()
            .find(|row| row.channel_id != first_row.channel_id || row.tlc_id != first_row.tlc_id)
            .context("staggered MPP second hold row missing")?;
        ensure!(
            second_row.hold_expire_at > first_row.hold_expire_at,
            "staggered MPP shard inherited the first deadline (second={} <= first={})",
            second_row.hold_expire_at,
            first_row.hold_expire_at
        );
        let missing_key = (second_row.channel_id, second_row.tlc_id);
        self.runtime.store(payee)?.remove_payment_hold_tlc(
            &payment_hash,
            &missing_key.0,
            missing_key.1,
        );

        self.runtime.crash(payee);
        self.step()?;
        self.runtime.restart(payee);
        self.until("random staggered MPP payee restarted", |s| {
            Ok((s.runtime.node_available(payee)
                && relays.iter().all(|&relay| s.runtime.link(relay, payee)))
            .then_some(()))
        })?;
        for (relay, channel) in relays.into_iter().zip(final_channels.iter()) {
            self.wait_online(relay, payee, channel)?;
        }
        crate::oracle::HoldDeadlinePreservationOracle::audit(&self.runtime)?;
        let recovered = self
            .runtime
            .store(payee)?
            .get_payment_hold_tlcs(payment_hash);
        let recovered_row = recovered
            .iter()
            .find(|row| row.channel_id == missing_key.0 && row.tlc_id == missing_key.1)
            .context("restart did not rebuild the missing staggered MPP hold row")?;
        ensure!(
            recovered_row.hold_expire_at > first_row.hold_expire_at,
            "recovered staggered MPP shard copied the first deadline (recovered={} <= first={})",
            recovered_row.hold_expire_at,
            first_row.hold_expire_at
        );

        third_blackhole.heal(&mut self.runtime);
        let _ = Fault::Disconnect(relays[delayed_third], payee).inject(&mut self.runtime)?;
        let outcome = self.until("random staggered MPP payment reaches terminal", |s| {
            Ok(s.runtime
                .payment_status(payer, payment_hash)
                .filter(|status| status.is_final()))
        })?;
        self.until("random staggered MPP hold rows drain", |s| {
            Ok(s.runtime
                .store(payee)?
                .get_payment_hold_tlcs(payment_hash)
                .is_empty()
                .then_some(()))
        })?;
        self.until("random staggered MPP channel TLCs drain", |s| {
            Ok(probe_channels
                .iter()
                .all(|(left, right, channel)| {
                    [*left, *right].iter().all(|node| {
                        s.runtime
                            .channel(*node, channel)
                            .is_some_and(|state| !state.any_tlc_pending())
                    })
                })
                .then_some(()))
        })?;
        if outcome == PaymentStatus::Success {
            ensure!(
                self.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Paid),
                "successful random staggered MPP payment did not mark its invoice Paid"
            );
        }
        self.runtime.note(format_args!(
            "random staggered-mpp-deadline terminal={outcome:?} gap_ms={clock_gap_ms}"
        ));
        self.coverage.hit("chaos_staggered_mpp_deadline_restart");
        Ok(())
    }

    /// Generalized manual-hold restart & same-hash relay collision probe for `random --chaos`:
    /// 1. Sends a manual hold invoice (no preimage) over a random surviving channel, crashes and
    ///    restarts the payee after commit, asserts `HoldDeadlinePreservationOracle` (#5), and
    ///    settles via `SettleInvoice` (#4).
    /// 2. Sends a 2-hop hold payment while the relay node ALSO holds an open local invoice with
    ///    the EXACT SAME `payment_hash`, crashes and restarts the relay, and asserts the relay
    ///    does NOT index the forwarded upstream TLC as a local invoice hold (#1).
    fn run_random_manual_hold_and_relay_collision(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        rng: &mut StdRng,
    ) -> Result<()> {
        let amount: u128 = 50_000;
        let min_bal: u128 = 500_000;
        let live: Vec<&Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
            })
            .collect();

        // Part 1: Manual hold invoice -> payee crash/restart -> SettleInvoice (#4, #5)
        let mut direct_candidates: Vec<(usize, usize, Hash256)> = Vec::new();
        for e in &live {
            for (u, v) in [(e.sender, e.receiver), (e.receiver, e.sender)] {
                if self
                    .runtime
                    .channel(u, &e.channel)
                    .is_some_and(|st| st.get_local_balance() >= min_bal)
                {
                    direct_candidates.push((u, v, e.channel));
                }
            }
        }
        if let Some(&(payer, payee, ch)) = direct_candidates.choose(rng) {
            let preimage = Hash256::from(rng.random::<[u8; 32]>());
            let payment_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                .hash(preimage)
                .into();
            let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
            self.runtime.note(format_args!(
                "random manual-hold-restart {}->{} ch={ch}",
                NAMES[payer], NAMES[payee]
            ));
            let sent = self.pay(
                payer,
                fnn::fiber::payment::SendPaymentCommand {
                    invoice: Some(invoice),
                    ..Default::default()
                },
            )?;
            ensure!(sent == payment_hash);
            let committed = self.until("random manual-hold payee commits TLC", |s| {
                use fnn::invoice::InvoiceStore;
                if s.runtime
                    .payment_status(payer, payment_hash)
                    .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                {
                    return Ok(Some(false));
                }
                Ok((s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(fnn::invoice::CkbInvoiceStatus::Received))
                .then_some(true))
            })?;
            if committed {
                self.runtime.crash(payee);
                self.step()?;
                self.runtime.restart(payee);
                self.until("random manual-hold payee online after restart", |s| {
                    Ok(s.runtime.channel_online(payer, payee, &ch).then_some(()))
                })?;
                crate::oracle::HoldDeadlinePreservationOracle::audit(&self.runtime)?;
                let mut settle_reply = self.runtime.request(payee, |reply| {
                    fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                })?;
                self.until("random manual-hold settle after restart", |_| {
                    crate::scenario::receive(&mut settle_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("settle manual hold after restart: {e:?}"))
                })?;
                self.until("random manual-hold payment succeeds", |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(fnn::fiber::PaymentStatus::Success))
                    .then_some(()))
                })?;
                self.coverage.hit("chaos_manual_hold_restart_settle");
            }
        }

        // Part 2: Same-hash open local invoice on relay + restart (#1)
        let mut two_hop_candidates: Vec<(usize, usize, usize)> = Vec::new();
        for (i, e1) in live.iter().enumerate() {
            for (j, e2) in live.iter().enumerate() {
                if i == j {
                    continue;
                }
                for (u1, v1) in [(e1.sender, e1.receiver), (e1.receiver, e1.sender)] {
                    for (u2, v2) in [(e2.sender, e2.receiver), (e2.receiver, e2.sender)] {
                        if v1 == u2
                            && u1 != v2
                            && !live.iter().any(|e| {
                                (e.sender == u1 && e.receiver == v2)
                                    || (e.sender == v2 && e.receiver == u1)
                            })
                            && self
                                .runtime
                                .channel(u1, &e1.channel)
                                .is_some_and(|st| st.get_local_balance() >= min_bal)
                            && self
                                .runtime
                                .channel(v1, &e2.channel)
                                .is_some_and(|st| st.get_local_balance() >= min_bal)
                        {
                            two_hop_candidates.push((u1, v1, v2));
                        }
                    }
                }
            }
        }
        if let Some(&(payer, _hint_relay, payee)) = two_hop_candidates.choose(rng) {
            let preimage = Hash256::from(rng.random::<[u8; 32]>());
            let payment_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                .hash(preimage)
                .into();
            let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
            let sent = self.pay(
                payer,
                fnn::fiber::payment::SendPaymentCommand {
                    invoice: Some(invoice),
                    ..Default::default()
                },
            )?;
            ensure!(sent == payment_hash);
            let received = self.until("random same-hash-relay payee receives hold TLC", |s| {
                use fnn::invoice::InvoiceStore;
                if s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(fnn::invoice::CkbInvoiceStatus::Received)
                {
                    return Ok(Some(true));
                }
                if s.runtime
                    .payment_status(payer, payment_hash)
                    .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                {
                    return Ok(Some(false));
                }
                Ok(None)
            })?;
            if received {
                // Find the actual relay node forwarding this payment_hash.
                let actual_relay = (0..self.runtime.peers.len()).find(|&n| {
                    n != payer
                        && n != payee
                        && live.iter().any(|e| {
                            (e.sender == n || e.receiver == n)
                                && self.runtime.channel(n, &e.channel).is_some_and(|st| {
                                    st.tlc_state
                                        .received_tlcs
                                        .tlcs
                                        .iter()
                                        .any(|t| t.payment_hash == payment_hash)
                                })
                        })
                });
                if let Some(relay) = actual_relay {
                    // Register an open local invoice with the EXACT SAME payment_hash on relay!
                    let _ = self.create_public_hold_invoice(relay, amount, payment_hash)?;
                    self.runtime.note(format_args!(
                        "random same-hash-relay-restart {}->{}->{} hash={payment_hash}",
                        NAMES[payer], NAMES[relay], NAMES[payee]
                    ));
                    self.runtime.crash(relay);
                    self.step()?;
                    self.runtime.restart(relay);
                    self.until("random same-hash-relay online after restart", |s| {
                        Ok(s.runtime.node_available(relay).then_some(()))
                    })?;
                    for _ in 0..5 {
                        self.step()?;
                    }
                    // #1 invariant: relay must NOT index its forwarded upstream TLC as a local invoice hold!
                    use fnn::fiber::channel::ChannelActorStateStore;
                    let relay_holds = self
                        .runtime
                        .store(relay)?
                        .get_node_hold_tlcs()
                        .remove(&payment_hash)
                        .unwrap_or_default();
                    ensure!(
                        relay_holds.is_empty(),
                        "PR #1798 Review #1 REPRODUCED: relay {} indexed {} forwarded upstream TLC(s) as local invoice hold for same-hash payment {payment_hash}",
                        NAMES[relay],
                        relay_holds.len()
                    );
                    self.coverage.hit("chaos_same_hash_relay_restart");
                }
                // Settle cleanly at payee so the payment finishes.
                let mut settle_reply = self.runtime.request(payee, |reply| {
                    fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                })?;
                self.until("random same-hash-relay settle payee", |_| {
                    crate::scenario::receive(&mut settle_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("settle same-hash-relay payee: {e:?}"))
                })?;
                self.until("random same-hash-relay payment succeeds", |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(fnn::fiber::PaymentStatus::Success))
                    .then_some(()))
                })?;
                // Also exercise the queued-forward window (PR #1798 Review #1 follow-up):
                // hold downstream AddTlc on the relay's outgoing channel so the relay has a
                // queued forward (`is_waiting_forward_result_for_received_tlc` with no
                // `forwarding_tlc` yet) while holding a same-hash Open local invoice, then
                // crash & restart relay and verify recovery leaves the queued forward alone.
                if let Some(relay) = actual_relay {
                    if live.iter().any(|e| {
                        (e.sender == relay && e.receiver == payee)
                            || (e.sender == payee && e.receiver == relay)
                    }) {
                        // Put `relay -> payee` into `waiting_ack == true` by blackholing
                        // `RevokeAndAckV2` from `payee -> relay` during a tiny dummy hold probe,
                        // so the subsequent `q_hash` forward from `payer -> relay -> payee` gets
                        // queued in `retryable_tlc_operations` (no `forwarding_tlc` yet!).
                        let d_preimage = Hash256::from(rng.random::<[u8; 32]>());
                        let d_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                            .hash(d_preimage)
                            .into();
                        let d_invoice = self.create_public_hold_invoice(payee, 10_000, d_hash)?;
                        let bh_ack = crate::scenario::faults::Fault::BlackholePeer {
                            from: payee,
                            to: relay,
                            matcher: crate::host::FrameMatcher::kind(
                                crate::host::FrameKindFilter::RevokeAndAckV2,
                            ),
                        }
                        .inject(&mut self.runtime)?;
                        let _ = self.pay(
                            relay,
                            fnn::fiber::payment::SendPaymentCommand {
                                invoice: Some(d_invoice),
                                ..Default::default()
                            },
                        )?;
                        let down_waiting =
                            self.until("random downstream channel enters waiting_ack", |s| {
                                use fnn::invoice::InvoiceStore;
                                if s.runtime
                                    .payment_status(relay, d_hash)
                                    .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                                    || s.runtime.store(payee)?.get_invoice_status(&d_hash)
                                        == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                {
                                    return Ok(Some(false));
                                }
                                let any_waiting = live.iter().any(|e| {
                                    ((e.sender == relay && e.receiver == payee)
                                        || (e.sender == payee && e.receiver == relay))
                                        && s.runtime
                                            .channel(relay, &e.channel)
                                            .is_some_and(|st| st.tlc_state.waiting_ack)
                                });
                                Ok(any_waiting.then_some(true))
                            })?;
                        if down_waiting {
                            let q_preimage = Hash256::from(rng.random::<[u8; 32]>());
                            let q_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
                                .hash(q_preimage)
                                .into();
                            let q_invoice =
                                self.create_public_hold_invoice(payee, amount, q_hash)?;
                            let _ = self.create_public_hold_invoice(relay, amount, q_hash)?;
                            let _ = self.pay(
                                payer,
                                fnn::fiber::payment::SendPaymentCommand {
                                    invoice: Some(q_invoice),
                                    ..Default::default()
                                },
                            )?;
                            let queued =
                                self.until("random queued-forward reaches relay", |s| {
                                    use fnn::invoice::InvoiceStore;
                                    if s.runtime
                                        .payment_status(payer, q_hash)
                                        .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
                                        || s.runtime.store(payee)?.get_invoice_status(&q_hash)
                                            == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                    {
                                        return Ok(Some(false));
                                    }
                                    let already_forwarded = live.iter().any(|e| {
                                        (e.sender == relay || e.receiver == relay)
                                            && s.runtime.channel(relay, &e.channel).is_some_and(
                                                |st| {
                                                    st.tlc_state.received_tlcs.tlcs.iter().any(
                                                        |t| {
                                                            t.payment_hash == q_hash
                                                                && t.forwarding_tlc.is_some()
                                                        },
                                                    )
                                                },
                                            )
                                    });
                                    if already_forwarded {
                                        return Ok(Some(false));
                                    }
                                    let is_waiting = live.iter().any(|e| {
                                        (e.sender == relay || e.receiver == relay)
                                            && s.runtime.channel(relay, &e.channel).is_some_and(
                                                |st| {
                                                    st.tlc_state.received_tlcs.tlcs.iter().any(
                                                        |t| {
                                                            t.payment_hash == q_hash
                                                                && t.applied_flags.contains(
                                                                    fnn::fiber::AppliedFlags::ADD,
                                                                )
                                                                && t.forwarding_tlc.is_none()
                                                                && st
                                                                    .waiting_forward_tlc_tasks
                                                                    .contains_key(&t.tlc_id)
                                                        },
                                                    )
                                                },
                                            )
                                    });
                                    Ok(is_waiting.then_some(true))
                                })?;
                            if queued {
                                self.runtime.note(format_args!(
                                    "random queued-forward-same-hash-restart {}->{}->{} hash={q_hash}",
                                    NAMES[payer], NAMES[relay], NAMES[payee]
                                ));
                                self.runtime.crash(relay);
                                self.step()?;
                                self.runtime.restart(relay);
                                self.until("random queued-forward relay online", |s| {
                                    Ok(s.runtime.node_available(relay).then_some(()))
                                })?;
                                for _ in 0..5 {
                                    self.step()?;
                                }
                                use fnn::fiber::channel::ChannelActorStateStore;
                                let relay_holds = self
                                    .runtime
                                    .store(relay)?
                                    .get_node_hold_tlcs()
                                    .remove(&q_hash)
                                    .unwrap_or_default();
                                ensure!(
                                    relay_holds.is_empty(),
                                    "PR #1798 Review #1 (queued forward) REPRODUCED: relay {} indexed {} queued-forward TLC(s) as local invoice hold for {q_hash}",
                                    NAMES[relay],
                                    relay_holds.len()
                                );
                                self.coverage.hit("chaos_queued_forward_same_hash_restart");
                            }
                            bh_ack.heal(&mut self.runtime);
                            let _ = crate::scenario::faults::Fault::Disconnect(relay, payee)
                                .inject(&mut self.runtime)?;
                            // Wait until both `d_hash` and `q_hash` reach `Received` (or fail) on payee
                            // before settling them so `SettleInvoice` is never called prematurely.
                            let _ = self.until("random queued-forward payee receives both", |s| {
                                use fnn::invoice::InvoiceStore;
                                let d_ready = s.runtime.store(payee)?.get_invoice_status(&d_hash)
                                    == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                    || s.runtime.payment_status(relay, d_hash)
                                        == Some(fnn::fiber::PaymentStatus::Failed);
                                let q_ready = s.runtime.store(payee)?.get_invoice_status(&q_hash)
                                    == Some(fnn::invoice::CkbInvoiceStatus::Received)
                                    || s.runtime.payment_status(payer, q_hash)
                                        == Some(fnn::fiber::PaymentStatus::Failed);
                                Ok((d_ready && q_ready).then_some(()))
                            });
                            let _ = self.runtime.request(payee, |reply| {
                                fnn::fiber::FiberActorCommand::SettleInvoice(
                                    d_hash, d_preimage, reply,
                                )
                            });
                            let _ = self.runtime.request(payee, |reply| {
                                fnn::fiber::FiberActorCommand::SettleInvoice(
                                    q_hash, q_preimage, reply,
                                )
                            });
                            self.until("random queued-forward payment finalized", |s| {
                                let q_done = matches!(
                                    s.runtime.payment_status(payer, q_hash),
                                    Some(
                                        fnn::fiber::PaymentStatus::Success
                                            | fnn::fiber::PaymentStatus::Failed
                                    )
                                );
                                let d_done = matches!(
                                    s.runtime.payment_status(relay, d_hash),
                                    Some(
                                        fnn::fiber::PaymentStatus::Success
                                            | fnn::fiber::PaymentStatus::Failed
                                    )
                                );
                                Ok((q_done && d_done).then_some(()))
                            })?;
                            for _ in 0..10 {
                                self.step()?;
                            }
                        } else {
                            bh_ack.heal(&mut self.runtime);
                            let _ = self.runtime.request(payee, |reply| {
                                fnn::fiber::FiberActorCommand::SettleInvoice(
                                    d_hash, d_preimage, reply,
                                )
                            });
                            let _ = self.until("random dummy hold finalized", |s| {
                                Ok(matches!(
                                    s.runtime.payment_status(relay, d_hash),
                                    Some(
                                        fnn::fiber::PaymentStatus::Success
                                            | fnn::fiber::PaymentStatus::Failed
                                    )
                                )
                                .then_some(()))
                            });
                            for _ in 0..10 {
                                self.step()?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Generalized `AbandonChannel` + restart probe for `random --chaos` (#8, #7):
    /// opens a channel while dropping `AcceptChannel` so it stays in `WaitingForPeer`, calls
    /// `AbandonChannel`, immediately crashes and restarts the initiator, and lets the global
    /// `OpeningRecordOracle` verify the opening record does not remain stuck in `WaitingForPeer`.
    fn run_random_abandon_channel_restart(&mut self, nodes: usize, rng: &mut StdRng) -> Result<()> {
        if nodes < 2 {
            return Ok(());
        }
        let initiator = rng.random_range(0..nodes);
        let mut peer = rng.random_range(0..nodes - 1);
        if peer >= initiator {
            peer += 1;
        }
        if !self.runtime.node_available(initiator) || !self.runtime.node_available(peer) {
            return Ok(());
        }
        let open_reply = self.runtime.request(initiator, |reply| {
            fnn::fiber::FiberActorCommand::OpenChannel(
                fnn::fiber::network::OpenChannelCommand {
                    pubkey: self.runtime.peers[peer],
                    funding_amount: FUNDING_AMOUNT / 10,
                    public: true,
                    one_way: false,
                    shutdown_script: None,
                    funding_udt_type_script: None,
                    commitment_fee_rate: None,
                    commitment_delay_epoch: None,
                    funding_fee_rate: None,
                    tlc_expiry_delta: None,
                    tlc_min_value: None,
                    tlc_fee_proportional_millionths: None,
                    max_tlc_value_in_flight: None,
                    max_tlc_number_in_flight: None,
                },
                reply,
            )
        })?;
        let Ok(open_res) = self.reply("random abandon open channel", open_reply) else {
            return Ok(());
        };
        let temp_id = open_res.channel_id;
        self.runtime.note(format_args!(
            "random abandon-channel-restart {}->{} ch={temp_id}",
            NAMES[initiator], NAMES[peer]
        ));
        let abandon_reply = self.runtime.request(initiator, |reply| {
            fnn::fiber::FiberActorCommand::AbandonChannel(temp_id, reply)
        })?;
        let _ = self.reply("random abandon channel RPC", abandon_reply);
        // Crash & restart initiator immediately to exercise abandoned-channel startup replay (#8).
        self.runtime.crash(initiator);
        self.step()?;
        self.runtime.restart(initiator);
        self.until("random abandon initiator online after restart", |s| {
            Ok(s.runtime.node_available(initiator).then_some(()))
        })?;
        self.until("random abandon channels reestablished", |s| {
            use fnn::fiber::channel::ChannelActorStateStore;
            let stuck = s
                .runtime
                .store(initiator)?
                .get_all_channel_states()
                .into_iter()
                .any(|st| {
                    matches!(st.state, fnn::fiber::ChannelState::ChannelReady)
                        && st.reestablishing
                        && s.runtime.peers.contains(&st.remote_pubkey)
                });
            Ok((!stuck).then_some(()))
        })?;
        crate::oracle::OpeningRecordOracle::audit(&self.runtime)?;
        self.coverage.hit("chaos_abandon_channel_restart");
        Ok(())
    }

    /// Generalized cooperative-close shallow-reorg probe for `random --chaos`:
    /// picks a random surviving channel, forces first-inclusion observation while
    /// `CreateTxTracer` is offline, injects a 1-block reorg, verifies watchtower
    /// protection was NOT prematurely retired, and finishes cooperative close.
    fn run_random_coop_close_reorg(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        rng: &mut StdRng,
    ) -> Result<Option<Hash256>> {
        let candidates: Vec<&Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
                    && self
                        .runtime
                        .channel(edge.sender, &edge.channel)
                        .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
                    && self
                        .runtime
                        .channel(edge.receiver, &edge.channel)
                        .is_some_and(|st| !st.any_tlc_pending() && !st.tlc_state.waiting_ack)
            })
            .collect();
        let Some(&edge) = candidates.choose(rng) else {
            return Ok(None);
        };
        let (closer, peer) = if rng.random() {
            (edge.sender, edge.receiver)
        } else {
            (edge.receiver, edge.sender)
        };
        let ch = edge.channel;
        self.start_watchtowers([closer, peer])?;
        self.drain_external_watchtowers()?;
        self.runtime.note(format_args!(
            "random coop-close-reorg {}->{} channel={ch}",
            NAMES[closer], NAMES[peer]
        ));

        self.runtime.chain_access[closer].set_for(
            crate::chain_fault::ChainEndpoint::Actor,
            "CreateTxTracer",
            crate::chain_fault::ChainFault::Offline,
        );
        let close_reply = self.runtime.request(closer, |reply| {
            fnn::fiber::FiberActorCommand::ControlFiberChannel(
                fnn::fiber::channel::ChannelCommandWithId {
                    channel_id: ch,
                    command: fnn::fiber::channel::ChannelCommand::Shutdown(
                        fnn::fiber::channel::ShutdownCommand {
                            close_script: None,
                            fee_rate: None,
                            force: false,
                        },
                        reply,
                    ),
                },
            )
        })?;
        self.reply("random coop-close-reorg initiate shutdown", close_reply)?;

        let close_tx_hash = self.until("random coop close tx committed at depth 1", |s| {
            let Some(st) = s.runtime.channel(closer, &ch) else {
                return Ok(None);
            };
            let Some(tx_hash) = st
                .session
                .closing
                .as_ref()
                .and_then(|c| c.transaction.as_ref())
                .map(|tx| Hash256::from(tx.calc_tx_hash()))
            else {
                return Ok(None);
            };
            let committed = matches!(
                s.runtime.chain.tx_status(tx_hash),
                Some(ckb_types::core::tx_pool::TxStatus::Committed(..))
            );
            Ok(committed.then_some(tx_hash))
        })?;

        self.scan_onchain([closer])?;
        for _ in 0..8 {
            self.step()?;
        }
        self.drain_external_watchtowers()?;

        let reorged = self.runtime.chain.reorg_committed_tx(close_tx_hash);
        ensure!(
            reorged,
            "random coop-close-reorg expected 1-confirmation tx {close_tx_hash} to reorg"
        );
        if let Ok(tower) = self.server_tower(closer) {
            if let Some(store) = tower.store.borrow().clone() {
                use fnn::watchtower::WatchtowerStore;
                let owner = self.tower_owner_node_id(closer);
                let still_watched = store
                    .get_watch_channels_with_nodes()
                    .into_iter()
                    .any(|(id, item)| id == owner && item.channel_id == ch);
                ensure!(
                    still_watched,
                    "random coop-close-reorg: node {} retired watchtower for {ch} on 1st Committed observation before confirmation depth",
                    NAMES[closer]
                );
            }
        }
        self.runtime.chain_access[closer].set(crate::chain_fault::ChainFault::Healthy);
        self.runtime
            .chain
            .commit_staged_tx(close_tx_hash)
            .map_err(|e| anyhow::anyhow!("random coop-close-reorg recommit: {e}"))?;
        self.until("random coop-close-reorg finishes after confirmation", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([closer, peer])?;
            }
            let done = [closer, peer].into_iter().all(|n| {
                s.runtime
                    .channel(n, &ch)
                    .is_some_and(|st| matches!(st.state, fnn::fiber_types::ChannelState::Closed(_)))
            });
            Ok(done.then_some(()))
        })?;
        self.coverage.hit("chaos_coop_close_reorg");
        Ok(Some(ch))
    }

    /// Seeded active-TLC force-close + 1-block shallow reorg probe for `random --chaos`:
    /// on ~50% of `--chaos` seeds (domain-separated RNG), selects a surviving online edge,
    /// commits a live hold TLC, force-closes + confirms settlement, triggers a 1-block shallow
    /// reorg evicting the settlement (and optionally restarts the external watchtower), and
    /// verifies clean re-sweep, canonical spend uniqueness, watch-set, and payout consistency.
    fn run_random_active_tlc_force_close_reorg(
        &mut self,
        seed: u64,
        edges: &[Edge],
        excluded: &[Hash256],
    ) -> Result<Option<Hash256>> {
        let mut rng = domain_rng(seed, b"actreorg");
        let trigger_prob = if FaultProfile::from_seed(seed) == FaultProfile::ChainReorgStress {
            0.9
        } else {
            0.5
        };
        if !rng.random_bool(trigger_prob) {
            return Ok(None);
        }
        let min_bal: u128 = 100 * 100_000_000;
        let candidates: Vec<&Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
                    && [edge.sender, edge.receiver].into_iter().all(|node| {
                        self.runtime.channel(node, &edge.channel).is_some_and(|st| {
                            !st.any_tlc_pending()
                                && !st.tlc_state.waiting_ack
                                && st.funding_udt_type_script.is_none()
                        })
                    })
                    && [edge.sender, edge.receiver].into_iter().any(|node| {
                        self.runtime
                            .channel(node, &edge.channel)
                            .is_some_and(|st| st.get_local_balance() >= min_bal)
                    })
            })
            .collect();
        let Some(&edge) = candidates.choose(&mut rng) else {
            return Ok(None);
        };
        let (first, second) = if rng.random() {
            (edge.sender, edge.receiver)
        } else {
            (edge.receiver, edge.sender)
        };
        let endpoints = if self
            .runtime
            .channel(first, &edge.channel)
            .is_some_and(|st| st.get_local_balance() >= min_bal)
        {
            [first, second]
        } else {
            [second, first]
        };
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let restart_external_tower = rng.random_bool(0.5);
        self.active_tlc_force_close_reorg_probe(
            edge.channel,
            endpoints,
            preimage,
            restart_external_tower,
        )?;
        Ok(Some(edge.channel))
    }

    /// Generalized double-adjacent force-close probe for `random --chaos`:
    /// sends a 2-hop hold payment over two surviving adjacent channels, simultaneously
    /// force-closes BOTH hops, crashes the relay's watchtower before preimage reveal,
    /// reveals preimage at payee, restarts relay's watchtower, and verifies both hops
    /// settle on-chain with full preimage relay recovery.
    fn run_random_double_adjacent_force_close(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        rng: &mut StdRng,
    ) -> Result<()> {
        let amount: u128 = 100_000;
        let min_bal: u128 = 1_000_000;
        let live: Vec<&Edge> = edges
            .iter()
            .filter(|edge| {
                !excluded.contains(&edge.channel)
                    && self
                        .runtime
                        .channel_online(edge.sender, edge.receiver, &edge.channel)
            })
            .collect();
        let direct: BTreeSet<_> = live.iter().map(|e| link(e.sender, e.receiver)).collect();
        let mut pairs: Vec<(usize, usize, usize, Hash256, Hash256)> = Vec::new();
        for (i, e1) in live.iter().enumerate() {
            for (j, e2) in live.iter().enumerate() {
                if i == j {
                    continue;
                }
                for (u1, v1) in [(e1.sender, e1.receiver), (e1.receiver, e1.sender)] {
                    for (u2, v2) in [(e2.sender, e2.receiver), (e2.receiver, e2.sender)] {
                        if v1 == u2 && u1 != v2 && !direct.contains(&link(u1, v2)) {
                            let ok1 = self
                                .runtime
                                .channel(u1, &e1.channel)
                                .is_some_and(|st| st.get_local_balance() >= min_bal);
                            let ok2 = self
                                .runtime
                                .channel(v1, &e2.channel)
                                .is_some_and(|st| st.get_local_balance() >= min_bal);
                            if ok1 && ok2 {
                                pairs.push((u1, v1, v2, e1.channel, e2.channel));
                            }
                        }
                    }
                }
            }
        }
        let Some(&(payer, relay, payee, ch_up, ch_down)) = pairs.choose(rng) else {
            return Ok(());
        };
        self.start_watchtowers([payer, relay])?;
        self.start_watchtowers([relay, payee])?;
        self.drain_external_watchtowers()?;
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = fnn::fiber_types::HashAlgorithm::CkbHash
            .hash(preimage)
            .into();
        let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
        self.runtime.note(format_args!(
            "random double-adjacent-force-close {}->{}->{} up={ch_up} down={ch_down}",
            NAMES[payer], NAMES[relay], NAMES[payee]
        ));
        let sent_hash = self.pay(
            payer,
            fnn::fiber::payment::SendPaymentCommand {
                invoice: Some(invoice),
                ..Default::default()
            },
        )?;
        ensure!(sent_hash == payment_hash);

        let received = self.until("random double-fc payee commits hold TLC", |s| {
            use fnn::invoice::InvoiceStore;
            if s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                == Some(fnn::invoice::CkbInvoiceStatus::Received)
            {
                return Ok(Some(true));
            }
            if s.runtime
                .payment_status(payer, payment_hash)
                .is_some_and(|st| st == fnn::fiber::PaymentStatus::Failed)
            {
                return Ok(Some(false));
            }
            Ok(None)
        })?;
        if !received {
            // Drain any in-flight `RevokeAndAckV2` handshake after the payment failed.
            for _ in 0..10 {
                self.step()?;
            }
            return Ok(());
        }
        // Discover the exact two channels carrying the hold TLC (routing may pick another 2-hop relay).
        let (actual_relay, actual_up, actual_down) = {
            let mut found = None;
            for edge in &live {
                for (u, v) in [(edge.sender, edge.receiver), (edge.receiver, edge.sender)] {
                    if v == payee
                        && self
                            .runtime
                            .channel(payee, &edge.channel)
                            .is_some_and(|st| {
                                st.tlc_state
                                    .received_tlcs
                                    .tlcs
                                    .iter()
                                    .any(|t| t.payment_hash == payment_hash)
                            })
                    {
                        for up_edge in &live {
                            if up_edge.channel == edge.channel {
                                continue;
                            }
                            if ((up_edge.sender == payer && up_edge.receiver == u)
                                || (up_edge.receiver == payer && up_edge.sender == u))
                                && self.runtime.channel(u, &up_edge.channel).is_some_and(|st| {
                                    st.tlc_state
                                        .received_tlcs
                                        .tlcs
                                        .iter()
                                        .any(|t| t.payment_hash == payment_hash)
                                })
                            {
                                found = Some((u, up_edge.channel, edge.channel));
                            }
                        }
                    }
                }
            }
            let Some(triple) = found else {
                // Multi-hop (>2 hops) — settle normally and skip double-fc.
                let mut settle_reply = self.runtime.request(payee, |reply| {
                    fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
                })?;
                self.until("settle skipped hold invoice", |_| {
                    crate::scenario::receive(&mut settle_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("settle invoice: {e:?}"))
                })?;
                self.until("skipped hold payment succeeds", |s| {
                    Ok((s.runtime.payment_status(payer, payment_hash)
                        == Some(fnn::fiber::PaymentStatus::Success))
                    .then_some(()))
                })?;
                // Drain the final `RevokeAndAckV2` handshake so no pending TLC remains.
                for _ in 0..10 {
                    self.step()?;
                }
                return Ok(());
            };
            triple
        };
        let _ = (relay, ch_up, ch_down);
        self.start_watchtowers([payer, actual_relay])?;
        self.start_watchtowers([actual_relay, payee])?;
        self.until("random double-fc hops clean", |s| {
            let up_clean = s
                .runtime
                .channel(actual_relay, &actual_up)
                .is_some_and(|st| !st.tlc_state.waiting_ack);
            let down_clean = s
                .runtime
                .channel(actual_relay, &actual_down)
                .is_some_and(|st| !st.tlc_state.waiting_ack);
            Ok((up_clean && down_clean).then_some(()))
        })?;
        self.drain_external_watchtowers()?;

        for (node, ch, label) in [
            (payer, actual_up, "random double-fc close upstream"),
            (
                actual_relay,
                actual_down,
                "random double-fc close downstream",
            ),
        ] {
            let close_reply = self.runtime.request(node, |reply| {
                fnn::fiber::FiberActorCommand::ControlFiberChannel(
                    fnn::fiber::channel::ChannelCommandWithId {
                        channel_id: ch,
                        command: fnn::fiber::channel::ChannelCommand::Shutdown(
                            fnn::fiber::channel::ShutdownCommand {
                                close_script: None,
                                fee_rate: None,
                                force: true,
                            },
                            reply,
                        ),
                    },
                )
            })?;
            self.reply(label, close_reply)?;
        }

        self.until("random double-fc both commitment txs confirmed", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                s.scan_onchain([payer, actual_relay, payee])?;
            }
            let up_ok = s
                .runtime
                .channel(actual_relay, &actual_up)
                .is_some_and(|st| st.is_closed() && st.is_waiting_onchain_settlement());
            let down_ok = s
                .runtime
                .channel(actual_relay, &actual_down)
                .is_some_and(|st| st.is_closed() && st.is_waiting_onchain_settlement())
                && s.runtime
                    .channel(payee, &actual_down)
                    .is_some_and(|st| st.is_closed());
            Ok((up_ok && down_ok).then_some(()))
        })?;

        // Crash the relay's external watchtower before preimage reveal so the preimage lands
        // while the relay watchtower is offline, then restart it to exercise preimage-relay retry.
        // In shared external watchtower mode, payee and relay share the same server, so let payee's
        // preimage land first and then crash/restart the shared server before settlement.
        let shared_ext = self.is_shared_external_watchtower();
        let relay_server = self.tower_server_index(actual_relay);
        let relay_has_ext_tower = self
            .runtime
            .watchtowers
            .as_ref()
            .and_then(|towers| towers.get(relay_server))
            .is_some_and(|t| t.mode == crate::tower::TowerMode::External && *t.enabled.borrow());
        if relay_has_ext_tower && !shared_ext {
            self.runtime.crash_watchtower(relay_server);
            for _ in 0..3 {
                self.step()?;
            }
        }

        let mut settle_reply = self.runtime.request(payee, |reply| {
            fnn::fiber::FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        self.until("random double-fc payee settles hold invoice", |_| {
            crate::scenario::receive(&mut settle_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("settle invoice: {e:?}"))
        })?;

        if relay_has_ext_tower {
            if shared_ext {
                self.drain_external_watchtowers()?;
                self.runtime.crash_watchtower(relay_server);
            }
            for _ in 0..5 {
                self.step()?;
            }
            self.runtime.restart_watchtower(relay_server);
            self.until("random double-fc external watchtower restarted", |s| {
                Ok(s.tower(relay_server)?
                    .actor
                    .borrow()
                    .is_some()
                    .then_some(()))
            })?;
            self.coverage
                .hit("chaos_double_adjacent_fc_watchtower_restart");
        }

        // Advance past commitment_delay_epoch (~2 CKB epochs = 8h) so watchtowers claim on-chain.
        self.advance_clock_by(2 * 4 * 60 * 60 * 1_000);
        self.until("random double-fc both hops settle on-chain", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                for n in [payer, actual_relay, payee] {
                    let _ = s.watchtower_check(n);
                }
                s.scan_onchain([payer, actual_relay, payee])?;
            }
            let up_done = [payer, actual_relay].into_iter().all(|n| {
                s.runtime
                    .channel(n, &actual_up)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
            });
            let down_done = [actual_relay, payee].into_iter().all(|n| {
                s.runtime
                    .channel(n, &actual_down)
                    .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
            });
            Ok((up_done && down_done).then_some(()))
        })?;
        self.coverage.hit("chaos_double_adjacent_force_close");
        Ok(())
    }

    /// Seeded Swarm chaos probe exercising RPC-01 (watchtower notification RpcContext spoofing
    /// rejection) and LSP-01 (cross-tenant duplicate payment_hash delivery isolation) on the
    /// active random-seed LSP topology.
    fn run_random_lsp_tenant_isolation_and_notify_probe(
        &mut self,
        seed: u64,
        lsp_state: &crate::scenario::lsp::RandomLspState,
        node_count: usize,
    ) -> Result<()> {
        use fnn::fiber::channel::ChannelActorStateStore;
        use fnn::fiber::ChannelState;
        use fnn::fiber_types::{HashAlgorithm, NodeId};
        use fnn::invoice::CkbInvoiceStatus;
        use fnn::lsp::LspServiceMessage;
        use fnn::watchtower::WatchtowerStore;
        use serde_json::json;

        let mut rng = StdRng::seed_from_u64(seed ^ 0x0072_7063_6c73_7031);
        let lsp_node = lsp_state.lsp_node;
        if lsp_state.tenant_ids.is_empty() || !self.runtime.node_available(lsp_node) {
            return Ok(());
        }

        let is_wallet_online = |harness: &crate::harness::Harness, w: usize| {
            harness.wallets.borrow().get(w).is_some_and(|s| s.online)
        };

        // 1. RPC-01 chaos op: tenant with valid token sends standalone + batch watchtower
        //    notifications attempting to spoof NodeId::local() with tenant_scoped=false.
        let attacker_w = if lsp_state.tenant_ids.len() >= 2 {
            1
        } else {
            0
        };
        if !is_wallet_online(&self.runtime, attacker_w) {
            self.runtime.restart_wallet(attacker_w);
            self.wait_wallet_online(attacker_w)?;
        }
        if let Some(attacker_token) = self.wallet_call(attacker_w, |reply| {
            crate::lsp::WalletCommand::CurrentToken { reply }
        })? {
            let host_preimage = Hash256::from(rng.random::<[u8; 32]>());
            let host_hash: Hash256 = HashAlgorithm::CkbHash.hash(host_preimage).into();
            let spoof_preimage = Hash256::from(rng.random::<[u8; 32]>());
            let spoof_hash: Hash256 = HashAlgorithm::CkbHash.hash(spoof_preimage).into();
            {
                let store = self.runtime.store(lsp_node)?;
                store.insert_watch_preimage(NodeId::local(), host_hash, host_preimage);
            }
            let local_ctx = fiber_json_types::RpcContext {
                node_id: NodeId::local().to_string(),
                tenant_scoped: false,
            };
            let standalone = json!({
                "jsonrpc": "2.0",
                "method": "remove_preimage",
                "params": [
                    local_ctx,
                    fiber_json_types::RemovePreimageParams {
                        payment_hash: host_hash.into(),
                    }
                ]
            })
            .to_string();
            let resp = self.wallet_call(attacker_w, |reply| crate::lsp::WalletCommand::RawRpc {
                bearer_token: Some(attacker_token.clone()),
                raw_payload: standalone,
                reply,
            })?;
            ensure!(
                resp.trim().is_empty() || resp.trim() == "null",
                "chaos RPC-01: rejected standalone watchtower notification must remain silent per JSON-RPC 2.0 (body={resp:?})"
            );

            let batch = json!([
                {
                    "jsonrpc": "2.0",
                    "method": "create_preimage",
                    "params": [
                        local_ctx,
                        fiber_json_types::CreatePreimageParams {
                            payment_hash: spoof_hash.into(),
                            preimage: spoof_preimage.into(),
                        }
                    ]
                }
            ])
            .to_string();
            let batch_resp =
                self.wallet_call(attacker_w, |reply| crate::lsp::WalletCommand::RawRpc {
                    bearer_token: Some(attacker_token),
                    raw_payload: batch,
                    reply,
                })?;
            ensure!(
                batch_resp.trim().is_empty() || batch_resp.trim() == "null",
                "chaos RPC-01: batch of only rejected watchtower notifications must remain silent per JSON-RPC 2.0 (body={batch_resp:?})"
            );

            let store = self.runtime.store(lsp_node)?;
            ensure!(
                store.get_watch_preimage(&NodeId::local(), &host_hash) == Some(host_preimage),
                "chaos RPC-01: host watchtower preimage mutated by tenant notification"
            );
            ensure!(
                store
                    .get_watch_preimage(&NodeId::local(), &spoof_hash)
                    .is_none(),
                "chaos RPC-01: spoofed watchtower preimage created in host namespace"
            );
            store.remove_watch_preimage(NodeId::local(), host_hash);
            self.coverage.hit("chaos_rpc_watchtower_notify_isolation");
        }

        // 2. LSP-01 chaos op: two distinct hosted tenants register the SAME payment_hash;
        //    attacker settles a 1-shannon delivery first, then victim receives and settles
        //    its delivery for the same payment_hash without cross-tenant blocking.
        if lsp_state.tenant_ids.len() < 3 {
            return Ok(());
        }
        let mut payers = Vec::new();
        for node in 0..node_count {
            if node == lsp_node || !self.runtime.node_available(node) {
                continue;
            }
            if !self.runtime.link(node, lsp_node) {
                continue;
            }
            let has_liquidity = self.runtime.store(node).ok().is_some_and(|store| {
                store.get_all_channel_states().into_iter().any(|ch| {
                    ch.state == ChannelState::ChannelReady
                        && ch.remote_pubkey == self.runtime.peers[lsp_node]
                        && ch.get_local_balance() >= 200 * 100_000_000
                })
            });
            if has_liquidity {
                payers.push(node);
            }
        }
        if payers.len() < 2 {
            return Ok(());
        }
        let payer_a = payers[0];
        let payer_b = payers[1];
        let victim_w = 1usize;
        let attacker_w = 2usize;
        let victim_id = lsp_state.tenant_ids[victim_w].clone();
        let attacker_id = lsp_state.tenant_ids[attacker_w].clone();
        let _ = self.lsp_call(|reply| {
            LspServiceMessage::EvictTenant(lsp_state.tenant_ids[0].clone(), reply)
        });
        for w in [victim_w, attacker_w] {
            if !is_wallet_online(&self.runtime, w) {
                self.runtime.restart_wallet(w);
                self.wait_wallet_online(w)?;
            }
        }
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(victim_id.clone(), reply))?;
        let _ =
            self.lsp_call(|reply| LspServiceMessage::EnsureTenant(attacker_id.clone(), reply))?;
        self.wait_tenant_channel_online(&victim_id, lsp_state.tenant_channels[victim_w])?;
        self.wait_tenant_channel_online(&attacker_id, lsp_state.tenant_channels[attacker_w])?;

        let shared_pre = Hash256::from(rng.random::<[u8; 32]>());
        let shared_hash: Hash256 = HashAlgorithm::CkbHash.hash(shared_pre).into();
        let victim_inv = self.wallet_call(victim_w, |reply| {
            crate::lsp::WalletCommand::CreateHoldInvoice {
                amount: 100 * 100_000_000,
                payment_hash: shared_hash,
                preimage: shared_pre,
                reply,
            }
        })?;
        let attacker_inv = self.wallet_call(attacker_w, |reply| {
            crate::lsp::WalletCommand::CreateHoldInvoice {
                amount: 1,
                payment_hash: shared_hash,
                preimage: shared_pre,
                reply,
            }
        })?;

        let _ = self.pay(
            payer_b,
            SendPaymentCommand {
                invoice: Some(attacker_inv.invoice_address),
                ..Default::default()
            },
        )?;
        self.until("chaos LSP-01 attacker receives shared hash", |s| {
            let st = s
                .wallet_invoice_status_from_store(&attacker_id, shared_hash)
                .unwrap_or(None);
            Ok((st == Some(CkbInvoiceStatus::Received)).then_some(()))
        })?;
        self.wallet_call(attacker_w, |reply| {
            crate::lsp::WalletCommand::SettleInvoice {
                payment_hash: shared_hash,
                preimage: shared_pre,
                reply,
            }
        })?;
        self.until("chaos LSP-01 attacker delivery succeeds", |s| {
            Ok(
                (s.runtime.payment_status(payer_b, shared_hash) == Some(PaymentStatus::Success))
                    .then_some(()),
            )
        })?;

        let _ = self.pay(
            payer_a,
            SendPaymentCommand {
                invoice: Some(victim_inv.invoice_address),
                ..Default::default()
            },
        )?;
        self.until(
            "chaos LSP-01 victim receives shared hash after attacker settled",
            |s| {
                if s.runtime.payment_status(payer_a, shared_hash) == Some(PaymentStatus::Failed) {
                    anyhow::bail!(
                        "chaos LSP-01 VIOLATION: victim delivery for {shared_hash} blocked by co-hosted tenant"
                    );
                }
                let st = s
                    .wallet_invoice_status_from_store(&victim_id, shared_hash)
                    .unwrap_or(None);
                Ok((st == Some(CkbInvoiceStatus::Received)).then_some(()))
            },
        )?;
        self.wallet_call(victim_w, |reply| crate::lsp::WalletCommand::SettleInvoice {
            payment_hash: shared_hash,
            preimage: shared_pre,
            reply,
        })?;
        self.until("chaos LSP-01 victim delivery succeeds", |s| {
            let payer_ok =
                s.runtime.payment_status(payer_a, shared_hash) == Some(PaymentStatus::Success);
            let inv_ok = s
                .wallet_invoice_status_from_store(&victim_id, shared_hash)
                .unwrap_or(None)
                == Some(CkbInvoiceStatus::Paid);
            Ok((payer_ok && inv_ok).then_some(()))
        })?;
        self.wait_tenant_idle(&attacker_id)?;
        self.wait_tenant_idle(&victim_id)?;
        self.coverage.hit("chaos_lsp_cross_tenant_duplicate_hash");

        // 3. LSP-02 chaos op: saturate max_active_tenants=2 with idle victim/attacker in seeded
        //    LRU order, activate cold tenant[0] without manual eviction, verify the exact LRU
        //    tenant is evicted, then re-activate the evicted tenant via auto-LRU eviction.
        let cold_id = lsp_state.tenant_ids[0].clone();
        let (lru_id, mru_id) = if rng.random_bool(0.5) {
            (victim_id.clone(), attacker_id.clone())
        } else {
            (attacker_id.clone(), victim_id.clone())
        };
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(lru_id.clone(), reply))?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(mru_id.clone(), reply))?;
        self.wait_tenant_idle(&lru_id)?;
        self.wait_tenant_idle(&mru_id)?;

        let _ = self
            .lsp_call(|reply| LspServiceMessage::EnsureTenant(cold_id.clone(), reply))
            .context("chaos LSP-02 VIOLATION: cold tenant blocked by idle active slots")?;
        let statuses = self.lsp_call(LspServiceMessage::ListTenants)?;
        let is_active = |id: &fnn::lsp::TenantId| {
            statuses
                .iter()
                .find(|s| &s.record.tenant_id == id)
                .is_some_and(|s| s.runtime_status == fnn::lsp::TenantRuntimeStatus::Active)
        };
        ensure!(
            !is_active(&lru_id) && is_active(&mru_id) && is_active(&cold_id),
            "chaos LSP-02 expected LRU {lru_id} evicted while {mru_id} & {cold_id} active; got {:?}",
            statuses
        );
        // Restore victim & attacker active via automatic LRU eviction of cold_id.
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(mru_id.clone(), reply))?;
        let _ = self.lsp_call(|reply| LspServiceMessage::EnsureTenant(lru_id.clone(), reply))?;
        self.wait_tenant_idle(&lru_id)?;
        self.coverage.hit("chaos_lsp_active_tenant_lru_eviction");
        Ok(())
    }

    /// Generalized DIFF-01 chaos op (`peer_shutdown_during_hold_tlc`):
    /// Opens a fresh channel between a seeded core pair, commits a manual hold TLC, has the
    /// payer send cooperative `ShutdownV2` (entering `ShuttingDown(AWAITING_PENDING_TLCS)`),
    /// advances the clock past `tlc.expiry`, asserts `SettleInvoice` rejects and expires the
    /// invoice without persisting the preimage, and verifies `maintain_expiring_received_tlcs`
    /// removes the expired received TLC off-chain.
    fn run_random_peer_shutdown_during_hold_tlc(
        &mut self,
        core: [usize; 4],
        rng: &mut StdRng,
    ) -> Result<()> {
        use fnn::fiber::channel::{
            ChannelCommand, ChannelCommandWithId, ShutdownCommand, DEFAULT_COMMITMENT_FEE_RATE,
        };
        use fnn::fiber::ChannelState;
        use fnn::fiber_types::{InboundTlcStatus, ShuttingDownFlags, TlcStatus};
        use fnn::invoice::PreimageStore;

        let pairs = [(core[0], core[1]), (core[1], core[3]), (core[0], core[2])];
        let &(payer, payee) = pairs.choose(rng).expect("non-empty core pairs");
        if !self.runtime.node_available(payer) || !self.runtime.node_available(payee) {
            return Ok(());
        }
        let ch = self
            .open_between(payer, payee, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let funding = self
            .runtime
            .channel(payer, &ch)
            .context("missing payer channel for peer_shutdown_during_hold_tlc")?
            .get_funding_transaction_outpoint()
            .context("missing funding outpoint")?;

        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let amount = rng.random_range(100..=400) * 100_000_000;
        let invoice = self.create_public_hold_invoice(payee, amount, payment_hash)?;
        self.send_direct_routed_payment(payer, payee, funding, invoice, amount, payment_hash)?;

        self.until(
            "chaos peer_shutdown_during_hold_tlc reaches Received",
            |s| {
                let received = s.runtime.store(payee)?.get_invoice_status(&payment_hash)
                    == Some(CkbInvoiceStatus::Received);
                let committed = s.runtime.channel(payee, &ch).is_some_and(|st| {
                    st.tlc_state.received_tlcs.tlcs.iter().any(|t| {
                        t.payment_hash == payment_hash
                            && matches!(t.status, TlcStatus::Inbound(InboundTlcStatus::Committed))
                    })
                });
                Ok((received && committed).then_some(()))
            },
        )?;

        let tlc_expiry = self
            .runtime
            .channel(payee, &ch)
            .and_then(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .find(|t| t.payment_hash == payment_hash)
                    .map(|t| t.expiry)
            })
            .context("missing hold TLC on payee")?;

        let mut shutdown_reply = self.runtime.request(payer, |reply| {
            FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                channel_id: ch,
                command: ChannelCommand::Shutdown(
                    ShutdownCommand {
                        close_script: None,
                        fee_rate: Some(ckb_types::core::FeeRate(DEFAULT_COMMITMENT_FEE_RATE)),
                        force: false,
                    },
                    reply,
                ),
            })
        })?;
        self.until(
            "chaos peer_shutdown_during_hold_tlc shutdown accepted",
            |_| {
                crate::scenario::receive(&mut shutdown_reply)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("{e}"))
            },
        )?;

        self.until("chaos payee enters ShuttingDown(AWAITING_PENDING_TLCS)", |s| {
            Ok(s.runtime
                .channel(payee, &ch)
                .is_some_and(|st| {
                    matches!(
                        st.state,
                        ChannelState::ShuttingDown(flags)
                            if flags.contains(ShuttingDownFlags::AWAITING_PENDING_TLCS)
                                && !flags.contains(ShuttingDownFlags::WAITING_COMMITMENT_CONFIRMATION)
                    )
                })
                .then_some(()))
        })?;

        self.advance_clock_past(tlc_expiry + 10_000);
        let mut settle_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::SettleInvoice(payment_hash, preimage, reply)
        })?;
        let settle_res = self.until("chaos SettleInvoice reply after tlc.expiry", |_| {
            crate::scenario::receive(&mut settle_reply)
        })?;
        ensure!(
            settle_res.is_err(),
            "peer_shutdown_during_hold_tlc: SettleInvoice succeeded after tlc.expiry on ShuttingDown channel {ch}"
        );
        ensure!(
            self.runtime.store(payee)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Expired),
            "peer_shutdown_during_hold_tlc: expected Expired invoice status"
        );
        ensure!(
            self.runtime
                .store(payee)?
                .get_preimage(&payment_hash)
                .is_none(),
            "peer_shutdown_during_hold_tlc: preimage persisted for expired hold invoice"
        );

        self.until("chaos payee removes expired TLC during ShuttingDown", |s| {
            let cleared = s.runtime.channel(payee, &ch).is_some_and(|st| {
                st.tlc_state
                    .received_tlcs
                    .tlcs
                    .iter()
                    .all(|t| t.payment_hash != payment_hash || t.removed_reason.is_some())
            });
            Ok(cleared.then_some(()))
        })?;

        // Finish closing the channel (cooperatively or via watchtower if the payer's expiry
        // check escalated to force-close) so LivenessOracle/ConsistencyOracle see steady state.
        self.start_watchtowers([payer, payee])?;
        self.advance_clock_by(2 * 4 * 60 * 60 * 1_000);
        self.until(
            "chaos peer_shutdown_during_hold_tlc channel finishes closing",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    for n in [payer, payee] {
                        let _ = s.watchtower_check(n);
                    }
                    s.scan_onchain([payer, payee])?;
                }
                let done = [payer, payee].into_iter().all(|n| {
                    s.runtime
                        .channel(n, &ch)
                        .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
                });
                Ok(done.then_some(()))
            },
        )?;
        self.coverage.hit("peer_shutdown_during_hold_tlc");
        Ok(())
    }

    /// Generalized CH-01 chaos op (`cross_asset_tlc_probe`):
    /// Opens a fresh CKB channel between a seeded core pair, creates a UDT invoice on the payee,
    /// and probes the payee with a matching-hash CKB TLC over the CKB channel. Verifies the
    /// payee rejects the wrong-asset TLC and never transitions the UDT invoice out of `Open`.
    fn run_random_cross_asset_tlc_probe(
        &mut self,
        core: [usize; 4],
        rng: &mut StdRng,
    ) -> Result<()> {
        let pairs = [(core[0], core[1]), (core[1], core[3]), (core[0], core[2])];
        let &(payer, payee) = pairs.choose(rng).expect("non-empty core pairs");
        if !self.runtime.node_available(payer) || !self.runtime.node_available(payee) {
            return Ok(());
        }
        let ch_ckb = self
            .open_between(payer, payee, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
            .channel;
        let ckb_funding = self
            .runtime
            .channel(payer, &ch_ckb)
            .context("missing CKB channel for cross_asset_tlc_probe")?
            .get_funding_transaction_outpoint()
            .context("missing CKB funding outpoint")?;

        let udt_script = ckb_types::packed::Script::default();
        let preimage = Hash256::from(rng.random::<[u8; 32]>());
        let payment_hash: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payment_secret = Hash256::from(rng.random::<[u8; 32]>());
        let amount: u128 = rng.random_range(5_000..=15_000);
        let payee_key = Privkey::from([(payee + 1) as u8; 32]);
        let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .udt_type_script(udt_script)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        let mut add_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(udt_invoice, Some(preimage), reply)
        })?;
        self.until("chaos cross_asset_tlc_probe UDT invoice added", |_| {
            crate::scenario::receive(&mut add_reply)?
                .transpose()
                .map_err(Into::into)
        })?;

        let decoy_ckb_invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment_hash)
            .payment_secret(payment_secret)
            .allow_mpp(true)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
        self.send_direct_routed_payment(
            payer,
            payee,
            ckb_funding,
            decoy_ckb_invoice.to_string(),
            amount,
            payment_hash,
        )?;

        self.until(
            "chaos cross_asset_tlc_probe wrong-asset CKB payment fails",
            |s| {
                Ok(
                    (s.runtime.payment_status(payer, payment_hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            },
        )?;
        ensure!(
            self.runtime.store(payee)?.get_invoice_status(&payment_hash)
                == Some(CkbInvoiceStatus::Open),
            "cross_asset_tlc_probe: UDT invoice unexpectedly settled by CKB TLC"
        );
        self.coverage.hit("cross_asset_tlc_probe");
        Ok(())
    }

    /// Seeded random-order adversarial gossip chaos exercising NET-01..NET-04 invariants:
    /// randomized combinations of `Cursor::max()` ban-bypass + post-ban gossip drop,
    /// unknown-channel `ChannelUpdateLimiter` flood vs honest peer update survival,
    /// and unauthenticated / phantom (wrong-lock & spent-cell) `ChannelAnnouncement` injection.
    fn run_random_adversarial_gossip_chaos(&mut self, seed: u64) -> Result<()> {
        use ckb_types::core::{ScriptHashType, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellInput, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::{
            get_chain_hash, NetworkActorMessage, PeerDisconnectReason, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilter, BroadcastMessagesFilterResult,
            ChannelAnnouncement, ChannelUpdate, ChannelUpdateChannelFlags,
            ChannelUpdateMessageFlags, Cursor,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::fiber_types::{AnnouncedNodeName, FeatureVector, NodeAnnouncement, UdtCfgInfos};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedChainClientHook, SimulatedGossipTransport, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, RwLock};

        struct NoopSup;
        #[async_trait::async_trait]
        impl Actor for NoopSup {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }

        struct NoopTransport;
        impl SimulatedGossipTransport for NoopTransport {
            fn send_gossip(
                &self,
                _session_id: TentacleSessionId,
                _message: GossipMessage,
            ) -> fnn::Result<()> {
                Ok(())
            }
        }

        struct BanCollector(Arc<Mutex<Vec<(Pubkey, PeerDisconnectReason)>>>);
        #[async_trait::async_trait]
        impl Actor for BanCollector {
            type Msg = NetworkActorMessage;
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
            async fn handle(
                &self,
                _myself: ActorRef<Self::Msg>,
                message: Self::Msg,
                _state: &mut Self::State,
            ) -> std::result::Result<(), ActorProcessingErr> {
                if let NetworkActorMessage::PublicCommand(PublicNetworkCommand::DisconnectPeer(
                    peer,
                    reason,
                    reply,
                )) = message
                {
                    self.0.lock().unwrap().push((peer, reason));
                    if let Some(reply) = reply {
                        let _ = reply.send(Ok(()));
                    }
                }
                Ok(())
            }
        }

        #[derive(Debug)]
        struct RpcCounter(Arc<AtomicUsize>);
        #[async_trait::async_trait]
        impl SimulatedChainClientHook for RpcCounter {
            async fn before_client_request(&self, request: &'static str) -> anyhow::Result<()> {
                if request == "get_transaction" {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                Ok(())
            }
        }

        let mut rng = StdRng::seed_from_u64(seed ^ 0x676f_7373_6970_6368);
        let mut ops = [0u8, 1, 2];
        ops.shuffle(&mut rng);

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()?;
        let tick_rt = |rt: &tokio::runtime::Runtime, dur: Duration| {
            rt.block_on(async {
                tokio::task::yield_now().await;
                tokio::time::sleep(dur).await;
                tokio::task::yield_now().await;
            });
        };

        let dir = self
            .runtime
            .storage_root
            .join(format!("swarm-gossip-{seed}"));
        std::fs::create_dir_all(&dir)?;
        let _disk = crate::sqlite_vfs::SimulatedDisk::new(&dir).map_err(|e| anyhow::anyhow!(e))?;
        let store = open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
            .map_err(|e| anyhow::anyhow!(e))?;

        let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
        let get_tx_calls = Arc::new(AtomicUsize::new(0));
        let mut chain_client = MockCkbChainClient::new(mock_chain_state.clone());
        chain_client.simulation_hook = Some(Arc::new(RpcCounter(get_tx_calls.clone())));
        let disconnects = Arc::new(Mutex::new(Vec::new()));

        let rand_key = |rng: &mut StdRng| -> Privkey {
            let mut b = [0u8; 32];
            rng.fill(&mut b);
            b[0] |= 1;
            Privkey::from(b)
        };
        let victim_pk = rand_key(&mut rng).pubkey();
        let honest_pk = rand_key(&mut rng).pubkey();
        let attacker_pk = rand_key(&mut rng).pubkey();
        let bypass_pk = rand_key(&mut rng).pubkey();
        let phantom_pk = rand_key(&mut rng).pubkey();

        let (_sup, _sup_h, _probe, _probe_h, _chain_actor, _chain_h, _svc, handle) =
            rt.block_on(async {
                let (sup, sup_h) = Actor::spawn(None, NoopSup, ()).await?;
                let (probe, probe_h) =
                    Actor::spawn(None, BanCollector(disconnects.clone()), ()).await?;
                let (chain_actor, chain_h) = Actor::spawn(
                    None,
                    MockChainActor::new(),
                    (None, mock_chain_state.clone()),
                )
                .await?;
                let cfg = GossipConfig::simulation(
                    victim_pk,
                    Duration::from_millis(200),
                    GossipPolicyConfig::default(),
                );
                let (svc, handle) = GossipService::start_simulated(
                    cfg,
                    store.clone(),
                    chain_actor.clone(),
                    chain_client.clone(),
                    Some(probe.clone()),
                    sup.get_cell(),
                    Arc::new(NoopTransport),
                )
                .await;
                Ok::<_, anyhow::Error>((
                    sup,
                    sup_h,
                    probe,
                    probe_h,
                    chain_actor,
                    chain_h,
                    svc,
                    handle,
                ))
            })?;

        let chain_hash = get_chain_hash();
        let now_ms = self.clock_ms();

        for (idx, pk) in [honest_pk, attacker_pk, bypass_pk, phantom_pk]
            .into_iter()
            .enumerate()
        {
            handle
                .peer_connected(pk, TentacleSessionId::from(100 + idx), false)
                .map_err(|e| anyhow::anyhow!(e))?;
        }
        tick_rt(&rt, Duration::from_millis(10));

        for op in ops {
            match op {
                0 => {
                    // Randomized NET-01 limiter flood + honest peer survival check.
                    let n1 = rand_key(&mut rng);
                    let n2 = rand_key(&mut rng);
                    let mut sk = [0u8; 32];
                    rng.fill(&mut sk);
                    sk[0] |= 1;
                    let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &sk)?;
                    let op_honest =
                        OutPoint::new(Hash256::from(rng.random::<[u8; 32]>()).into(), 0);
                    let mut ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: op_honest.clone(),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: FUNDING_AMOUNT,
                        udt_type_script: None,
                    };
                    let msg = ca.message_to_sign();
                    ca.node1_signature = Some(n1.sign(msg));
                    ca.node2_signature = Some(n2.sign(msg));
                    ca.ckb_signature =
                        Some(SchnorrSignature(SECP256K1.sign_schnorr(&msg, &ckb_kp)));
                    store.save_channel_announcement(now_ms.saturating_sub(500), ca);

                    let flood_batches = rng.random_range(3..=6u32);
                    for _ in 0..flood_batches {
                        let msgs = (0..500)
                            .map(|_| {
                                BroadcastMessage::ChannelUpdate(ChannelUpdate {
                                    signature: None,
                                    chain_hash,
                                    channel_outpoint: OutPoint::new(
                                        Hash256::from(rng.random::<[u8; 32]>()).into(),
                                        0,
                                    ),
                                    timestamp: now_ms.saturating_add(1),
                                    message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                                    channel_flags: ChannelUpdateChannelFlags::empty(),
                                    tlc_expiry_delta: 3600,
                                    tlc_minimum_value: 1000,
                                    tlc_fee_proportional_millionths: 100,
                                })
                            })
                            .collect();
                        handle
                            .receive_message(
                                attacker_pk,
                                GossipMessage::BroadcastMessagesFilterResult(
                                    BroadcastMessagesFilterResult { messages: msgs },
                                ),
                            )
                            .map_err(|e| anyhow::anyhow!(e))?;
                    }
                    let ts = now_ms.saturating_add(25);
                    let mut cu = ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: op_honest.clone(),
                        timestamp: ts,
                        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 3600,
                        tlc_minimum_value: 1000,
                        tlc_fee_proportional_millionths: 200,
                    };
                    cu.signature = Some(n1.sign(cu.message_to_sign()));
                    handle
                        .receive_message(
                            honest_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelUpdate(cu)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..10 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        !disconnects
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(pk, _)| *pk == honest_pk),
                        "swarm gossip chaos: honest peer wrongfully disconnected"
                    );
                    ensure!(
                        store
                            .get_latest_channel_update(&op_honest, true)
                            .is_some_and(|saved| saved.timestamp == ts),
                        "swarm gossip chaos: honest ChannelUpdate dropped after attacker flood"
                    );
                    self.coverage.hit("swarm_gossip_limiter_chaos");
                }
                1 => {
                    // Randomized NET-02 Cursor::max() ban bypass + post-ban ingress drop.
                    handle
                        .receive_message(
                            bypass_pk,
                            GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                                chain_hash,
                                after_cursor: Cursor::max(),
                            }),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    let dk = rand_key(&mut rng);
                    let na = BroadcastMessage::NodeAnnouncement(NodeAnnouncement::new_signed(
                        AnnouncedNodeName([b'g'; 32]),
                        FeatureVector::default(),
                        Vec::new(),
                        &dk,
                        chain_hash,
                        now_ms.saturating_add(30),
                        0,
                        UdtCfgInfos(Vec::new()),
                        "0.0.0-sw".to_owned(),
                    ));
                    handle
                        .receive_message(
                            bypass_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![na; 1001],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..5 {
                        tick_rt(&rt, Duration::from_millis(20));
                    }
                    ensure!(
                        disconnects
                            .lock()
                            .unwrap()
                            .iter()
                            .any(|(pk, r)| *pk == bypass_pk
                                && matches!(r, PeerDisconnectReason::Banned)),
                        "swarm gossip chaos: Cursor::max() bypassed ban disconnection"
                    );
                    let post_k = rand_key(&mut rng);
                    let post_na = NodeAnnouncement::new_signed(
                        AnnouncedNodeName([b'p'; 32]),
                        FeatureVector::default(),
                        Vec::new(),
                        &post_k,
                        chain_hash,
                        now_ms.saturating_add(40),
                        0,
                        UdtCfgInfos(Vec::new()),
                        "0.0.0-pb".to_owned(),
                    );
                    handle
                        .receive_message(
                            bypass_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::NodeAnnouncement(post_na)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..10 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        store
                            .get_latest_node_announcement_timestamp(&post_k.pubkey())
                            .is_none(),
                        "swarm gossip chaos: post-ban NodeAnnouncement accepted"
                    );
                    self.coverage.hit("swarm_gossip_ban_gate_chaos");
                }
                _ => {
                    // Randomized NET-03 / NET-04: unsigned CA (0 RPC) + phantom wrong-lock & spent CA.
                    let n1 = rand_key(&mut rng);
                    let n2 = rand_key(&mut rng);
                    let mut sk = [0u8; 32];
                    rng.fill(&mut sk);
                    sk[0] |= 1;
                    let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &sk)?;
                    let unsigned_ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: OutPoint::new(
                            Hash256::from(rng.random::<[u8; 32]>()).into(),
                            0,
                        ),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: FUNDING_AMOUNT,
                        udt_type_script: None,
                    };
                    let rpc_before = get_tx_calls.load(Ordering::SeqCst);
                    handle
                        .receive_message(
                            phantom_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelAnnouncement(
                                        unsigned_ca,
                                    )],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..5 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        get_tx_calls.load(Ordering::SeqCst) == rpc_before,
                        "swarm gossip chaos: unsigned CA triggered CKB RPC"
                    );

                    // Spent FundingLock cell must be rejected.
                    let pubkey_hash = &HashAlgorithm::CkbHash
                        .hash(ckb_kp.x_only_public_key().0.serialize())[0..20];
                    let funding_tx = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(2_000 * 100_000_000u64)
                                .lock(get_script_by_contract(Contract::FundingLock, pubkey_hash))
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let spent_op = OutPoint::new(funding_tx.hash(), 0);
                    let spend_tx = TransactionBuilder::default()
                        .input(CellInput::new(spent_op.clone(), 0))
                        .output(
                            CellOutput::new_builder()
                                .capacity(1_999 * 100_000_000u64)
                                .lock(
                                    Script::new_builder()
                                        .code_hash(Hash256::from([0x77; 32]))
                                        .hash_type(ScriptHashType::Type)
                                        .build(),
                                )
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    {
                        let mut st = mock_chain_state.write().unwrap();
                        for tx in [funding_tx, spend_tx] {
                            let h: Hash256 = tx.hash().into();
                            let b = st.txs.len() as u64 + 1;
                            st.txs.insert(
                                h,
                                fnn::ckb::client::GetTxResponse {
                                    transaction: Some(tx),
                                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                                        b,
                                        Hash256::from([0xbc; 32]).into(),
                                        0,
                                    ),
                                },
                            );
                        }
                    }
                    let mut spent_ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: spent_op.clone(),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: 1_000 * 100_000_000,
                        udt_type_script: None,
                    };
                    let m = spent_ca.message_to_sign();
                    spent_ca.node1_signature = Some(n1.sign(m));
                    spent_ca.node2_signature = Some(n2.sign(m));
                    spent_ca.ckb_signature =
                        Some(SchnorrSignature(SECP256K1.sign_schnorr(&m, &ckb_kp)));
                    handle
                        .receive_message(
                            phantom_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelAnnouncement(spent_ca)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..10 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(50));
                    }
                    ensure!(
                        store.get_latest_channel_announcement(&spent_op).is_none(),
                        "swarm gossip chaos: spent FundingLock CA was accepted"
                    );
                    self.coverage.hit("swarm_gossip_phantom_ca_chaos");
                }
            }
        }
        Ok(())
    }

    /// Seeded random-order adversarial chaos exercising NET-06, NET-07, and TM-03 invariants:
    /// - NET-06: randomized `max_inbound_peers` + excess inbound peers must retain oldest honest
    ///   inbound peers, evict newest excess peers, and never leak `p2p_peers`/`p2p_peer_features`.
    /// - NET-07: multi-neighbor unaccepted `OpenChannelV2` burst against a random mesh victim must
    ///   keep pending unaccepted offers bounded at `<= 50` without blocking a fresh honest open.
    /// - TM-03: randomized `> u64::MAX` fee rates (`2^64 + delta`, `u128::MAX`) must saturate in
    ///   `ChannelUpdateInfo::from` and be rejected by `GossipService::verify_channel_update`.
    fn run_random_network_types_chaos(
        &mut self,
        seed: u64,
        topology: &Topology,
        edges: &[Edge],
    ) -> Result<()> {
        use crate::host::InjectedWireAction;
        use ckb_types::core::{EpochNumberWithFraction, TransactionBuilder};
        use ckb_types::packed::{Bytes, CellOutput, OutPoint, Script};
        use ckb_types::prelude::*;
        use fnn::ckb::contracts::{get_script_by_contract, Contract};
        use fnn::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
        use fnn::fiber::channel::{
            DEFAULT_COMMITMENT_FEE_RATE, DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT,
            MIN_COMMITMENT_DELAY_EPOCHS,
        };
        use fnn::fiber::config::FiberConfig;
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::graph::NetworkGraph;
        use fnn::fiber::network::{
            get_chain_hash, NetworkActor, NetworkActorMessage, NetworkActorStartArguments,
            NetworkServiceEvent, OpenChannelCommand, PeerConnectSource, PublicNetworkCommand,
        };
        use fnn::fiber::types::{
            BroadcastMessage, BroadcastMessagesFilterResult, ChannelAnnouncement, ChannelUpdate,
            ChannelUpdateChannelFlags, ChannelUpdateMessageFlags, FiberMessage, OpenChannelV2,
        };
        use fnn::fiber::{Pubkey, SchnorrSignature};
        use fnn::fiber_types::{ChannelFlags, ChannelTlcInfo, ChannelUpdateInfo};
        use fnn::simulation::{
            GossipConfig, GossipMessage, GossipPolicyConfig, GossipService,
            SimulatedGossipTransport, TaskTracker, TentacleSessionId,
        };
        use fnn::store::open_store_with_migration;
        use ractor::{Actor, ActorProcessingErr, ActorRef};
        use std::sync::{Arc, RwLock};

        struct NoopSup;
        #[async_trait::async_trait]
        impl Actor for NoopSup {
            type Msg = ();
            type State = ();
            type Arguments = ();
            async fn pre_start(
                &self,
                _myself: ActorRef<Self::Msg>,
                _args: Self::Arguments,
            ) -> std::result::Result<Self::State, ActorProcessingErr> {
                Ok(())
            }
        }

        struct NoopTransport;
        impl SimulatedGossipTransport for NoopTransport {
            fn send_gossip(
                &self,
                _session_id: TentacleSessionId,
                _message: GossipMessage,
            ) -> fnn::Result<()> {
                Ok(())
            }
        }

        fn tick_rt(rt: &tokio::runtime::Runtime, dur: Duration) {
            rt.block_on(async {
                tokio::time::sleep(dur).await;
            });
        }

        let mut rng = StdRng::seed_from_u64(seed ^ 0x4e45_5436_3754_4d33);
        let mut ops = [0u8, 1, 2];
        ops.shuffle(&mut rng);

        for op in ops {
            match op {
                0 => {
                    // Generalized NET-06: randomized inbound budget (1..=2) + excess (1..=2).
                    let max_inbound = rng.random_range(1..=2usize);
                    let excess = rng.random_range(1..=2usize);
                    let total_peers = max_inbound + excess;

                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .context("swarm NET-06 runtime")?;
                    let tmp = tempfile::tempdir().context("swarm NET-06 tempdir")?;

                    struct LoopbackNode {
                        pubkey: Pubkey,
                        address: fnn::fiber::Multiaddr,
                        actor: ActorRef<NetworkActorMessage>,
                        task: tokio::task::JoinHandle<()>,
                        events: tokio::sync::mpsc::Receiver<NetworkServiceEvent>,
                        tracker: TaskTracker,
                    }

                    let spawn_node = |dir: &std::path::Path, budget| -> Result<LoopbackNode> {
                        rt.block_on(async {
                            std::fs::create_dir_all(dir)?;
                            let store = open_store_with_migration(
                                dir,
                                true,
                                0,
                                Box::new(|_| true),
                                Box::new(|_| {}),
                            )
                            .map_err(|e| anyhow::anyhow!("open store failed: {e}"))?;
                            let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
                            let chain_client = MockCkbChainClient::new(mock_chain_state.clone());
                            let (chain_actor, _chain_h) =
                                Actor::spawn(None, MockChainActor::new(), (None, mock_chain_state))
                                    .await?;
                            let mut config = FiberConfig::default();
                            config.set_base_dir(dir.to_path_buf());
                            config.configure_simulation_loopback(budget);
                            let kp = config.read_or_generate_secret_key()?;
                            let pk = Privkey::from(
                                <[u8; 32]>::try_from(kp.as_ref()).expect("32-byte key"),
                            )
                            .pubkey();
                            let network_graph = Arc::new(tokio::sync::RwLock::new(
                                NetworkGraph::new(store.clone(), pk, false),
                            ));
                            let (event_tx, mut event_rx) = tokio::sync::mpsc::channel(256);
                            let tracker = TaskTracker::new();
                            let (actor, task) = Actor::spawn(
                                None,
                                NetworkActor::new(
                                    event_tx,
                                    chain_actor,
                                    store,
                                    None,
                                    network_graph,
                                    chain_client,
                                ),
                                NetworkActorStartArguments {
                                    config,
                                    tracker: tracker.clone(),
                                    default_shutdown_script: Script::default(),
                                },
                            )
                            .await?;
                            let addr = tokio::time::timeout(Duration::from_secs(5), async {
                                loop {
                                    match event_rx.recv().await {
                                        Some(NetworkServiceEvent::NetworkStarted(_, addrs, _)) => {
                                            return Ok::<_, anyhow::Error>(
                                                addrs
                                                    .first()
                                                    .context("empty listening addrs")?
                                                    .clone(),
                                            );
                                        }
                                        Some(_) => continue,
                                        None => anyhow::bail!("event channel closed"),
                                    }
                                }
                            })
                            .await
                            .context("wait NetworkStarted")??;
                            Ok(LoopbackNode {
                                pubkey: pk,
                                address: addr,
                                actor,
                                task,
                                events: event_rx,
                                tracker,
                            })
                        })
                    };

                    let mut target = spawn_node(&tmp.path().join("target"), Some(max_inbound))?;
                    let peers = (0..total_peers)
                        .map(|i| spawn_node(&tmp.path().join(format!("p-{i}")), Some(8)))
                        .collect::<Result<Vec<_>>>()?;
                    let peer_pks: Vec<_> = peers.iter().map(|peer| peer.pubkey).collect();
                    let target_actor = &target.actor;
                    rt.block_on(async {
                        for (i, peer) in peers.iter().enumerate() {
                            peer.actor
                                .send_message(NetworkActorMessage::new_command(
                                    PublicNetworkCommand::ConnectPeer(
                                        target.address.clone(),
                                        false,
                                        PeerConnectSource::Manual,
                                        None,
                                    ),
                                ))
                                .map_err(|e| anyhow::anyhow!("connect failed: {e}"))?;
                            // Observe each inbound connection before dialing the next, preserving
                            // the arrival order that the inbound budget is expected to retain.
                            tokio::time::timeout(Duration::from_secs(5), async {
                                let mut connected = false;
                                let mut evicted = i < max_inbound;
                                while !connected || !evicted {
                                    match target
                                        .events
                                        .recv()
                                        .await
                                        .context("target event channel closed")?
                                    {
                                        NetworkServiceEvent::PeerConnected(key, _)
                                            if key == peer.pubkey =>
                                        {
                                            connected = true;
                                        }
                                        NetworkServiceEvent::PeerDisConnected(key, _)
                                            if key == peer.pubkey =>
                                        {
                                            evicted = true;
                                        }
                                        _ => {}
                                    }
                                }
                                Ok::<_, anyhow::Error>(())
                            })
                            .await
                            .with_context(|| format!("swarm NET-06 peer {i} connect/eviction"))??;
                        }
                        Ok::<_, anyhow::Error>(())
                    })?;

                    let listed = rt.block_on(async {
                        ractor::call!(target_actor, |reply| {
                            NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers(
                                (),
                                reply,
                            ))
                        })
                        .map_err(|e| anyhow::anyhow!("ListPeers RPC failed: {e}"))?
                        .map_err(|e| anyhow::anyhow!("ListPeers error: {e}"))
                    })?;
                    let listed_pks: Vec<Pubkey> = listed.iter().map(|p| p.pubkey).collect();
                    ensure!(
                        listed_pks.len() == max_inbound
                            && peer_pks[..max_inbound]
                                .iter()
                                .all(|pk| listed_pks.contains(pk)),
                        "swarm NET-06: expected oldest {max_inbound} inbound peers retained, got {listed_pks:?}"
                    );
                    for &evicted_pk in &peer_pks[max_inbound..] {
                        let open_res = rt.block_on(async {
                            ractor::call!(target_actor, |reply| {
                                NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
                                    OpenChannelCommand {
                                        pubkey: evicted_pk,
                                        public: false,
                                        one_way: false,
                                        shutdown_script: None,
                                        funding_amount: FUNDING_AMOUNT,
                                        funding_udt_type_script: None,
                                        commitment_fee_rate: None,
                                        commitment_delay_epoch: None,
                                        funding_fee_rate: None,
                                        tlc_expiry_delta: None,
                                        tlc_min_value: None,
                                        tlc_fee_proportional_millionths: None,
                                        max_tlc_number_in_flight: None,
                                        max_tlc_value_in_flight: None,
                                    },
                                    reply,
                                ))
                            })
                            .map_err(|e| anyhow::anyhow!("OpenChannel call failed: {e}"))
                        })?;
                        ensure!(
                            matches!(
                                open_res,
                                Err(ref err)
                                    if err.contains("not connected")
                                        || err.contains("feature not found")
                            ),
                            "swarm NET-06: evicted peer {evicted_pk:?} leaked in p2p_peers/features: {open_res:?}"
                        );
                    }

                    let nodes = std::iter::once(target).chain(peers);
                    rt.block_on(async {
                        tokio::time::timeout(Duration::from_secs(5), async {
                            let nodes: Vec<_> = nodes.collect();
                            for node in &nodes {
                                node.actor.stop(None);
                                node.tracker.close();
                            }
                            for node in nodes {
                                node.task.await?;
                                node.tracker.wait().await;
                            }
                            Ok::<_, anyhow::Error>(())
                        })
                        .await
                    })
                    .context("swarm NET-06 node shutdown")??;
                    self.coverage.hit("swarm_net06_inbound_eviction_chaos");
                }
                1 => {
                    // Generalized NET-07: flood unaccepted OpenChannelV2 offers from mesh
                    // neighbors into a random victim and verify victim stays bounded (<= 50)
                    // and healthy without starving another neighbor.
                    let victim = topology.core[rng.random_range(0..topology.core.len())];
                    let neighbors: Vec<usize> = topology
                        .links
                        .iter()
                        .filter_map(|&(u, v)| {
                            if u == victim {
                                Some(v)
                            } else if v == victim {
                                Some(u)
                            } else {
                                None
                            }
                        })
                        .filter(|&p| self.runtime.link(p, victim))
                        .collect();
                    if neighbors.len() >= 2 {
                        // Grab a valid PubNonce from any existing channel on the victim.
                        let existing_sample = edges.iter().find_map(|e| {
                            let st = self.runtime.channel(victim, &e.channel)?;
                            let nonce = st
                                .session
                                .remote_nonce
                                .clone()
                                .or_else(|| st.session.bootstrap_remote_nonce.clone())?;
                            Some((
                                nonce,
                                st.get_local_shutdown_script(),
                                st.local_reserved_ckb_amount,
                            ))
                        });
                        if let Some((valid_nonce, shutdown_script, reserved_ckb_amount)) =
                            existing_sample
                        {
                            let chain_hash = get_chain_hash();
                            let commitment_delay_epoch =
                                EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1)
                                    .full_value();
                            let flood_per_peer = rng.random_range(12..=20usize);
                            let pending_before =
                                self.runtime.nodes.borrow()[victim].pending_channels.len();
                            let mut handles = Vec::new();
                            let mut baselines = Vec::new();
                            for &att in &neighbors {
                                let mut actions = Vec::with_capacity(flood_per_peer);
                                for _ in 0..flood_per_peer {
                                    let mut cid = [0u8; 32];
                                    rng.fill(&mut cid);
                                    let mut pk_seed = [0u8; 32];
                                    rng.fill(&mut pk_seed);
                                    pk_seed[0] |= 1;
                                    let pk = Privkey::from(pk_seed).pubkey();
                                    let msg = OpenChannelV2 {
                                        chain_hash,
                                        channel_id: Hash256::from(cid),
                                        funding_udt_type_script: None,
                                        funding_amount: FUNDING_AMOUNT,
                                        shutdown_script: shutdown_script.clone(),
                                        reserved_ckb_amount,
                                        funding_fee_rate: DEFAULT_FEE_RATE,
                                        commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
                                        commitment_delay_epoch,
                                        max_tlc_value_in_flight: FUNDING_AMOUNT,
                                        max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
                                        funding_pubkey: pk,
                                        tlc_basepoint: pk,
                                        first_per_commitment_point: pk,
                                        second_per_commitment_point: pk,
                                        channel_announcement_nonce: None,
                                        initial_commitment_nonce: valid_nonce.clone(),
                                        channel_flags: ChannelFlags::empty(),
                                        channel_features: 1,
                                    };
                                    actions.push(InjectedWireAction::SendFrame(
                                        FiberMessage::open_channel_v2(msg),
                                    ));
                                }
                                let sent_before =
                                    self.runtime.links[&(att, victim)].injected_sent();
                                let h = Fault::FloodWire {
                                    from: att,
                                    to: victim,
                                    actions,
                                    allow_malformed_disconnect: false,
                                }
                                .inject(&mut self.runtime)?;
                                baselines.push((att, sent_before));
                                handles.push(h);
                            }
                            self.until("swarm NET-07 OpenChannelV2 burst delivered", |s| {
                                let done = baselines.iter().all(|&(att, base)| {
                                    s.runtime.links[&(att, victim)].injected_sent()
                                        >= base + flood_per_peer as u64
                                });
                                Ok(done.then_some(()))
                            })?;
                            for _ in 0..20 {
                                self.step()?;
                            }
                            for h in handles {
                                h.heal(&mut self.runtime);
                            }
                            let pending_delta = self.runtime.nodes.borrow()[victim]
                                .pending_channels
                                .len()
                                .saturating_sub(pending_before);
                            ensure!(
                                pending_delta <= 50,
                                "swarm NET-07: victim {} pending offer delta {} exceeded 50",
                                NAMES[victim],
                                pending_delta
                            );
                            self.coverage.hit("swarm_net07_unaccepted_offer_cap_chaos");
                            // Expire the synthetic unaccepted flood offers so subsequent probes
                            // (e.g. UDT channel open from a neighbor) are not rate-limited by
                            // the per-peer pending offer cap.
                            let offer_ttl_ms = fnn::FiberConfig::default()
                                .funding_timeout_seconds
                                .saturating_add(60)
                                .saturating_mul(1_000);
                            self.advance_clock_by(offer_ttl_ms);
                            let pending_reply = self
                                .runtime
                                .request(victim, FiberActorCommand::GetPendingAcceptChannels)?;
                            let _ =
                                self.reply("prune expired NET-07 flood offers", pending_reply)?;
                        }
                    }
                }
                _ => {
                    // Generalized TM-03: randomized > u64::MAX fee rates must saturate in
                    // ChannelUpdateInfo::from and be rejected by GossipService::verify_channel_update.
                    let overflow_fee = if rng.random_bool(0.5) {
                        (1u128 << 64) + u128::from(rng.random_range(0..=1_000_000u64))
                    } else {
                        u128::MAX
                    };
                    let tlc_info = ChannelTlcInfo {
                        enabled: true,
                        timestamp: 1_000,
                        tlc_expiry_delta: 40,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: overflow_fee,
                    };
                    ensure!(
                        ChannelUpdateInfo::from(&tlc_info).fee_rate == u64::MAX,
                        "swarm TM-03: ChannelTlcInfo overflow fee {overflow_fee} did not saturate"
                    );

                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .start_paused(true)
                        .build()
                        .context("swarm TM-03 runtime")?;
                    let tmp = tempfile::tempdir().context("swarm TM-03 tempdir")?;
                    let store = open_store_with_migration(
                        tmp.path(),
                        true,
                        0,
                        Box::new(|_| true),
                        Box::new(|_| {}),
                    )
                    .map_err(|e| anyhow::anyhow!("open store failed: {e}"))?;
                    let mock_chain_state = Arc::new(RwLock::new(MockChainState::new()));
                    let chain_client = MockCkbChainClient::new(mock_chain_state.clone());

                    let rand_key = |rng: &mut StdRng| -> Privkey {
                        let mut b = [0u8; 32];
                        rng.fill(&mut b);
                        b[0] |= 1;
                        Privkey::from(b)
                    };
                    let victim_pk = rand_key(&mut rng).pubkey();
                    let bad_relay_pk = rand_key(&mut rng).pubkey();
                    let good_relay_pk = rand_key(&mut rng).pubkey();
                    let k1 = rand_key(&mut rng);
                    let k2 = rand_key(&mut rng);
                    let (n1, n2) = if k1.pubkey() < k2.pubkey() {
                        (k1, k2)
                    } else {
                        (k2, k1)
                    };

                    let (_sup, _sup_h, _ca, _ca_h, _svc, handle) = rt.block_on(async {
                        let (sup, sup_h) = Actor::spawn(None, NoopSup, ()).await?;
                        let (ca, ca_h) = Actor::spawn(
                            None,
                            MockChainActor::new(),
                            (None, mock_chain_state.clone()),
                        )
                        .await?;
                        let cfg = GossipConfig::simulation(
                            victim_pk,
                            Duration::from_millis(200),
                            GossipPolicyConfig::default(),
                        );
                        let (svc, handle) = GossipService::start_simulated(
                            cfg,
                            store.clone(),
                            ca.clone(),
                            chain_client.clone(),
                            None,
                            sup.get_cell(),
                            Arc::new(NoopTransport),
                        )
                        .await;
                        Ok::<_, anyhow::Error>((sup, sup_h, ca, ca_h, svc, handle))
                    })?;

                    let mut sk = [0u8; 32];
                    rng.fill(&mut sk);
                    sk[0] |= 1;
                    let ckb_kp = secp256k1::Keypair::from_seckey_slice(SECP256K1, &sk)?;
                    let pkh = &HashAlgorithm::CkbHash
                        .hash(ckb_kp.x_only_public_key().0.serialize())[0..20];
                    let funding_tx = TransactionBuilder::default()
                        .output(
                            CellOutput::new_builder()
                                .capacity(2_000 * 100_000_000u64)
                                .lock(get_script_by_contract(Contract::FundingLock, pkh))
                                .build(),
                        )
                        .output_data(Bytes::default())
                        .build();
                    let live_op = OutPoint::new(funding_tx.hash(), 0);
                    {
                        let h: Hash256 = funding_tx.hash().into();
                        let mut st = mock_chain_state.write().unwrap();
                        st.txs.insert(
                            h,
                            fnn::ckb::client::GetTxResponse {
                                transaction: Some(funding_tx),
                                tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                                    1,
                                    Hash256::from([0xbd; 32]).into(),
                                    0,
                                ),
                            },
                        );
                    }
                    let chain_hash = get_chain_hash();
                    let now_ms = self.clock_ms();
                    let mut ca = ChannelAnnouncement {
                        node1_signature: None,
                        node2_signature: None,
                        ckb_signature: None,
                        features: 0,
                        chain_hash,
                        channel_outpoint: live_op.clone(),
                        node1_id: n1.pubkey(),
                        node2_id: n2.pubkey(),
                        ckb_key: ckb_kp.x_only_public_key().0,
                        capacity: 2_000 * 100_000_000u128,
                        udt_type_script: None,
                    };
                    let ca_m = ca.message_to_sign();
                    ca.node1_signature = Some(n1.sign(ca_m));
                    ca.node2_signature = Some(n2.sign(ca_m));
                    ca.ckb_signature = Some(SchnorrSignature(
                        SECP256K1.sign_schnorr_no_aux_rand(&ca_m, &ckb_kp),
                    ));
                    handle
                        .peer_connected(bad_relay_pk, TentacleSessionId::from(1), false)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    handle
                        .peer_connected(good_relay_pk, TentacleSessionId::from(2), false)
                        .map_err(|e| anyhow::anyhow!(e))?;
                    tick_rt(&rt, Duration::from_millis(10));
                    handle
                        .receive_message(
                            good_relay_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelAnnouncement(ca)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..8 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(25));
                    }

                    let mut bad_cu = ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: live_op.clone(),
                        timestamp: now_ms.saturating_add(1_000),
                        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 40,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: overflow_fee,
                    };
                    bad_cu.signature = Some(n1.sign(bad_cu.message_to_sign()));
                    ensure!(
                        ChannelUpdateInfo::from(&bad_cu).fee_rate == u64::MAX,
                        "swarm TM-03: ChannelUpdate overflow fee {overflow_fee} did not saturate"
                    );
                    handle
                        .receive_message(
                            bad_relay_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelUpdate(bad_cu)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..8 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(25));
                    }
                    ensure!(
                        store.get_latest_channel_update(&live_op, true).is_none(),
                        "swarm TM-03: overflow ChannelUpdate (fee={overflow_fee}) was accepted"
                    );

                    let valid_fee = u128::from(rng.random_range(1..=10_000u64));
                    let mut good_cu = ChannelUpdate {
                        signature: None,
                        chain_hash,
                        channel_outpoint: live_op.clone(),
                        timestamp: now_ms.saturating_add(2_000),
                        message_flags: ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                        channel_flags: ChannelUpdateChannelFlags::empty(),
                        tlc_expiry_delta: 40,
                        tlc_minimum_value: 1_000,
                        tlc_fee_proportional_millionths: valid_fee,
                    };
                    good_cu.signature = Some(n1.sign(good_cu.message_to_sign()));
                    handle
                        .receive_message(
                            good_relay_pk,
                            GossipMessage::BroadcastMessagesFilterResult(
                                BroadcastMessagesFilterResult {
                                    messages: vec![BroadcastMessage::ChannelUpdate(good_cu)],
                                },
                            ),
                        )
                        .map_err(|e| anyhow::anyhow!(e))?;
                    for _ in 0..8 {
                        handle.tick_maintenance().map_err(|e| anyhow::anyhow!(e))?;
                        tick_rt(&rt, Duration::from_millis(25));
                    }
                    ensure!(
                        store
                            .get_latest_channel_update(&live_op, true)
                            .map(|u| u.tlc_fee_proportional_millionths)
                            == Some(valid_fee),
                        "swarm TM-03: valid control ChannelUpdate was not accepted"
                    );
                    self.coverage.hit("swarm_tm03_fee_rate_overflow_chaos");
                }
            }
        }
        Ok(())
    }

    /// Generalized WT-01 / WT-02 Swarm chaos op: on an eligible open CKB channel with BuiltIn
    /// watchtowers, commits an in-flight held HTLC, force-closes from the payer, submits an early
    /// counterparty balance sweep (`0xFE`) leaving the HTLC pending, and then randomly exercises
    /// either:
    /// - WT-01: reveal preimage and verify watchtower claims the pending HTLC before terminal sweep;
    /// - WT-02: submit a combined terminal settlement (`[0x00(preimage), 0xFF]`) and verify the
    ///   payer's watchtower preserves `preimage: Some(P)` and reconciles the payment to `Success`.
    fn run_random_watchtower_early_sweep_and_combined_terminal(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        rng: &mut StdRng,
    ) -> Result<()> {
        use crate::scenario::receive;
        use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        use fnn::fiber::payment::SendPaymentWithRouterCommand;
        use fnn::fiber_types::RouterHop;
        use rand::RngCore;

        let Some(wt) = self.runtime.watchtowers.as_ref() else {
            return Ok(());
        };
        if wt
            .first()
            .is_none_or(|t| t.mode != crate::tower::TowerMode::BuiltIn)
        {
            return Ok(());
        }
        let Some(candidate) = edges.iter().find(|e| {
            !excluded.contains(&e.channel)
                && self
                    .runtime
                    .channel(e.sender, &e.channel)
                    .is_some_and(|st| {
                        st.is_ready()
                            && st.funding_udt_type_script.is_none()
                            && st.get_local_balance() >= 1_000 * 100_000_000
                    })
                && self
                    .runtime
                    .channel(e.receiver, &e.channel)
                    .is_some_and(|st| st.is_ready())
        }) else {
            return Ok(());
        };
        let (payer, payee, channel) = (candidate.sender, candidate.receiver, candidate.channel);
        self.start_watchtowers([payer, payee])?;

        let from = self
            .runtime
            .channel(payer, &channel)
            .context("wt chaos payer channel")?;
        let funding = from
            .get_funding_transaction_outpoint()
            .context("wt chaos funding outpoint")?;
        let amount = (1_000 * 100_000_000).min(from.get_local_balance());
        let mut preimage_bytes = [0u8; 32];
        rng.fill_bytes(&mut preimage_bytes);
        let preimage = Hash256::from(preimage_bytes);
        let payment: Hash256 = HashAlgorithm::CkbHash.hash(preimage).into();
        let payee_key = fnn::fiber::Privkey::from([(payee + 1) as u8; 32]);
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(amount))
            .payment_hash(payment)
            .payee_pub_key(self.runtime.peers[payee].into())
            .build_with_sign(|message| {
                secp256k1::SECP256K1.sign_ecdsa_recoverable(message, &payee_key.0)
            })?;
        let invoice_string = invoice.to_string();
        let mut add_reply = self.runtime.request(payee, |reply| {
            FiberActorCommand::AddInvoice(invoice, None, reply)
        })?;
        self.until("wt chaos hold invoice recorded", |_| {
            receive(&mut add_reply)?.transpose().map_err(Into::into)
        })?;
        let pay_reply = self.runtime.request(payer, |reply| {
            FiberActorCommand::SendPaymentWithRouter(
                SendPaymentWithRouterCommand {
                    invoice: Some(invoice_string),
                    router: vec![RouterHop {
                        target: self.runtime.peers[payee],
                        channel_outpoint: funding.clone(),
                        amount_received: amount,
                        incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                    }],
                    ..Default::default()
                },
                reply,
            )
        })?;
        ensure!(self.reply("wt chaos send payment", pay_reply)?.payment_hash == payment);

        self.until("wt chaos held TLC committed", |s| {
            let received = s.runtime.nodes.borrow()[payee]
                .node
                .as_ref()
                .and_then(|n| n.store.get_invoice_status(&payment))
                == Some(CkbInvoiceStatus::Received);
            let ready = [payer, payee].into_iter().all(|n| {
                s.runtime
                    .channel(n, &channel)
                    .is_some_and(|st| !st.tlc_state.waiting_ack)
            });
            Ok((received && ready).then_some(()))
        })?;

        let commitment = self.confirm_force_close(channel, payer, payee)?;
        let do_combined_terminal = rng.random_bool(0.5);
        self.tower(payer)?.enabled.send_replace(false);
        self.tower(payee)?.enabled.send_replace(false);
        self.advance_clock_by(10_000);

        let (step1_tx, updated_witness) =
            self.submit_counterparty_early_balance_sweep(channel, payer, commitment)?;
        if do_combined_terminal {
            let _step2_tx = self.submit_combined_terminal_settlement(
                channel,
                payee,
                step1_tx,
                &updated_witness,
                preimage,
                false,
            )?;
        }
        self.tower(payer)?.enabled.send_replace(true);
        self.tower(payee)?.enabled.send_replace(true);
        self.until("wt chaos watchtowers restarted", |s| {
            Ok((s.tower(payer)?.actor.borrow().is_some()
                && s.tower(payee)?.actor.borrow().is_some())
            .then_some(()))
        })?;
        if !do_combined_terminal {
            let mut settle_reply = self.runtime.request(payee, |reply| {
                FiberActorCommand::SettleInvoice(payment, preimage, reply)
            })?;
            self.until("wt chaos preimage revealed", |_| {
                receive(&mut settle_reply)?.transpose().map_err(Into::into)
            })?;
        }

        self.until(
            "wt chaos early-sweep/combined-terminal settles and reconciles",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                    s.scan_onchain([payer, payee])?;
                }
                let settled = s.runtime.chain.commitment_settled(commitment);
                let payer_ok =
                    s.runtime.payment_status(payer, payment) == Some(PaymentStatus::Success);
                let closed = [payer, payee].into_iter().all(|n| {
                    s.runtime
                        .channel(n, &channel)
                        .is_some_and(|st| st.is_closed() && !st.is_waiting_onchain_settlement())
                });
                Ok((settled && payer_ok && closed).then_some(()))
            },
        )?;
        self.coverage
            .hit("chaos_watchtower_early_sweep_or_combined_terminal");
        Ok(())
    }

    /// Seeded Swarm chaos probe generalizing CH-02 (wrong-asset TLC custom_records poisoning +
    /// hold-invoice onion preimage injection), CH-03 (excessive `commitment_fee_rate` in
    /// `OpenChannelV2`), and CH-04 (oversized peer `close_script` in `ShutdownV2` inflating
    /// initiator fee past local budget).
    fn run_random_channel_fee_and_onion_adversarial_probe(
        &mut self,
        edges: &[Edge],
        excluded: &[Hash256],
        core: [usize; 4],
        rng: &mut StdRng,
    ) -> Result<()> {
        use crate::host::{FrameKindFilter, FrameMatcher};
        use crate::scenario::receive;
        use ckb_types::core::{Capacity, EpochNumberWithFraction, FeeRate};
        use ckb_types::packed::{CellOutput, Script};
        use ckb_types::prelude::{Builder, Entity, Pack};
        use fnn::fiber::channel::{
            ChannelActorStateStore, ChannelCommand, ChannelCommandWithId, ShutdownCommand,
            DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
        };
        use fnn::fiber::config::DEFAULT_FINAL_TLC_EXPIRY_DELTA;
        use fnn::fiber::network::get_chain_hash;
        use fnn::fiber::payment::SendPaymentWithRouterCommand;
        use fnn::fiber::types::{ChannelFlags, FiberMessage, OpenChannelV2, ShutdownV2};
        use fnn::fiber::{ChannelState, FiberActorCommand, HashAlgorithm, PaymentStatus, Privkey};
        use fnn::fiber_types::{
            AddTlcCommand, PaymentCustomRecords, PaymentHopData, PeeledPaymentOnionPacket,
            RouterHop,
        };
        use fnn::invoice::{
            CkbInvoiceStatus, Currency, InvoiceBuilder, InvoiceStore, PreimageStore,
        };
        use rand::RngCore;
        use secp256k1::SECP256K1;

        // 1. CH-02 + CH-03 on a live ready CKB edge from the mesh
        if let Some(candidate) = edges.iter().find(|e| {
            !excluded.contains(&e.channel)
                && self
                    .runtime
                    .channel_online(e.sender, e.receiver, &e.channel)
                && self
                    .runtime
                    .channel(e.sender, &e.channel)
                    .is_some_and(|st| {
                        st.is_ready()
                            && st.funding_udt_type_script.is_none()
                            && st.get_local_balance() >= 600 * 100_000_000
                    })
        }) {
            let (payer, payee, channel) = (candidate.sender, candidate.receiver, candidate.channel);
            let payer_state = self
                .runtime
                .channel(payer, &channel)
                .context("ch02/03 chaos payer channel")?;
            let funding = payer_state
                .get_funding_transaction_outpoint()
                .context("ch02/03 chaos funding outpoint")?;
            let valid_nonce = payer_state
                .session
                .remote_nonce
                .clone()
                .or_else(|| payer_state.session.bootstrap_remote_nonce.clone());
            let shutdown_script = payer_state.get_local_shutdown_script();
            let payee_key = Privkey::from([(payee + 1) as u8; 32]);

            // CH-02 Part A: wrong-asset CKB TLC targeting an Open UDT invoice must not persist custom_records.
            let mut p1_bytes = [0u8; 32];
            let mut s1_bytes = [0u8; 32];
            rng.fill_bytes(&mut p1_bytes);
            rng.fill_bytes(&mut s1_bytes);
            let udt_preimage = Hash256::from(p1_bytes);
            let udt_hash: Hash256 = HashAlgorithm::CkbHash.hash(udt_preimage).into();
            let udt_secret = Hash256::from(s1_bytes);
            let udt_amount: u128 = rng.random_range(1_000..=50_000);
            let udt_invoice = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(udt_amount))
                .payment_hash(udt_hash)
                .payment_secret(udt_secret)
                .udt_type_script(Script::default())
                .payee_pub_key(self.runtime.peers[payee].into())
                .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
            let mut add_udt = self.runtime.request(payee, |reply| {
                FiberActorCommand::AddInvoice(udt_invoice, Some(udt_preimage), reply)
            })?;
            self.until("chaos CH-02 add UDT invoice", |_| {
                receive(&mut add_udt)?.transpose().map_err(Into::into)
            })?;
            let decoy_ckb = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(udt_amount))
                .payment_hash(udt_hash)
                .payment_secret(udt_secret)
                .payee_pub_key(self.runtime.peers[payee].into())
                .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
            let poison_records = PaymentCustomRecords {
                data: [(1u32, b"chaos-poisoned-record".to_vec())]
                    .into_iter()
                    .collect(),
            };
            let pay_reply = self.runtime.request(payer, |reply| {
                FiberActorCommand::SendPaymentWithRouter(
                    SendPaymentWithRouterCommand {
                        invoice: Some(decoy_ckb.to_string()),
                        router: vec![RouterHop {
                            target: self.runtime.peers[payee],
                            channel_outpoint: funding.clone(),
                            amount_received: udt_amount,
                            incoming_tlc_expiry: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                        }],
                        custom_records: Some(poison_records),
                        ..Default::default()
                    },
                    reply,
                )
            })?;
            ensure!(
                self.reply("chaos CH-02 wrong-asset pay", pay_reply)?
                    .payment_hash
                    == udt_hash
            );
            self.until("chaos CH-02 wrong-asset payment fails", |s| {
                Ok(
                    (s.runtime.payment_status(payer, udt_hash) == Some(PaymentStatus::Failed))
                        .then_some(()),
                )
            })?;
            ensure!(
                self.runtime
                    .store(payee)?
                    .get_payment_custom_records(&udt_hash)
                    .is_none(),
                "chaos CH-02 VIOLATION: wrong-asset TLC persisted custom_records"
            );

            // CH-02 Part B: onion-supplied preimage targeting an Open Hold Invoice must be rejected.
            let mut p2_bytes = [0u8; 32];
            rng.fill_bytes(&mut p2_bytes);
            let hold_preimage = Hash256::from(p2_bytes);
            let hold_hash: Hash256 = HashAlgorithm::CkbHash.hash(hold_preimage).into();
            let hold_amount: u128 = 200 * 100_000_000;
            let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
                .amount(Some(hold_amount))
                .payment_hash(hold_hash)
                .payee_pub_key(self.runtime.peers[payee].into())
                .build_with_sign(|msg| SECP256K1.sign_ecdsa_recoverable(msg, &payee_key.0))?;
            let mut add_hold = self.runtime.request(payee, |reply| {
                FiberActorCommand::AddInvoice(hold_invoice, None, reply)
            })?;
            self.until("chaos CH-02 add Hold invoice", |_| {
                receive(&mut add_hold)?.transpose().map_err(Into::into)
            })?;
            let hold_expiry = self.clock_ms() + DEFAULT_FINAL_TLC_EXPIRY_DELTA * 2;
            let mut session_bytes = [0u8; 32];
            rng.fill_bytes(&mut session_bytes);
            session_bytes[0] |= 1;
            let peeled = PeeledPaymentOnionPacket::create(
                Privkey::from(session_bytes),
                vec![
                    PaymentHopData {
                        amount: hold_amount,
                        expiry: hold_expiry,
                        hash_algorithm: HashAlgorithm::CkbHash,
                        next_hop: Some(self.runtime.peers[payee]),
                        ..Default::default()
                    },
                    PaymentHopData {
                        amount: hold_amount,
                        expiry: hold_expiry,
                        payment_preimage: Some(hold_preimage),
                        hash_algorithm: HashAlgorithm::CkbHash,
                        ..Default::default()
                    },
                ],
                Some(hold_hash.as_ref().to_vec()),
                SECP256K1,
            )
            .map_err(|e| anyhow::anyhow!("chaos CH-02 onion: {e:?}"))?;
            let mut add_tlc = self.runtime.request(payer, |reply| {
                FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                    channel_id: channel,
                    command: ChannelCommand::AddTlc(
                        AddTlcCommand {
                            amount: hold_amount,
                            payment_hash: hold_hash,
                            attempt_id: None,
                            expiry: hold_expiry,
                            hash_algorithm: HashAlgorithm::CkbHash,
                            onion_packet: peeled.next,
                            shared_secret: [0u8; 32],
                            is_trampoline_hop: false,
                            previous_tlc: None,
                            upstream_tlc_key: None,
                        },
                        reply,
                    ),
                })
            })?;
            let _ = self.until("chaos CH-02 send AddTlc with onion preimage", |_| {
                receive(&mut add_tlc)?
                    .transpose()
                    .map_err(|e| anyhow::anyhow!("{e:?}"))
            })?;
            for _ in 0..30 {
                self.step()?;
            }
            ensure!(
                self.runtime
                    .store(payee)?
                    .get_preimage(&hold_hash)
                    .is_none(),
                "chaos CH-02 VIOLATION: onion preimage persisted for Hold Invoice"
            );
            ensure!(
                !matches!(
                    self.runtime.store(payee)?.get_invoice_status(&hold_hash),
                    Some(CkbInvoiceStatus::Paid)
                ),
                "chaos CH-02 VIOLATION: Hold Invoice auto-settled via onion preimage"
            );
            self.coverage
                .hit("chaos_ch02_pre_validation_and_hold_preimage");

            // CH-03: excessive commitment_fee_rate in OpenChannelV2 must be rejected.
            if let Some(valid_nonce) = valid_nonce {
                let mut cid_bytes = [0u8; 32];
                rng.fill_bytes(&mut cid_bytes);
                let forged_id = Hash256::from(cid_bytes);
                let excessive_rate = rng.random_range(200_000..=50_000_000);
                let forged_open = OpenChannelV2 {
                    chain_hash: get_chain_hash(),
                    channel_id: forged_id,
                    funding_udt_type_script: Some(Script::default()),
                    funding_amount: 10_000,
                    shutdown_script,
                    reserved_ckb_amount: 200 * 100_000_000,
                    funding_fee_rate: DEFAULT_FEE_RATE,
                    commitment_fee_rate: excessive_rate,
                    commitment_delay_epoch: EpochNumberWithFraction::new(
                        MIN_COMMITMENT_DELAY_EPOCHS,
                        0,
                        1,
                    )
                    .full_value(),
                    max_tlc_value_in_flight: 10_000,
                    max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
                    funding_pubkey: Privkey::from([0x71; 32]).pubkey(),
                    tlc_basepoint: Privkey::from([0x72; 32]).pubkey(),
                    first_per_commitment_point: Privkey::from([0x73; 32]).pubkey(),
                    second_per_commitment_point: Privkey::from([0x74; 32]).pubkey(),
                    channel_announcement_nonce: None,
                    initial_commitment_nonce: valid_nonce,
                    channel_flags: ChannelFlags::empty(),
                    channel_features: 1,
                };
                let sent_before = self.runtime.links[&(payer, payee)].injected_sent();
                let flood = Fault::FloodWire {
                    from: payer,
                    to: payee,
                    actions: vec![crate::host::InjectedWireAction::SendFrame(
                        FiberMessage::open_channel_v2(forged_open),
                    )],
                    allow_malformed_disconnect: false,
                }
                .inject(&mut self.runtime)?;
                self.until("chaos CH-03 forged OpenChannelV2 delivered", |s| {
                    Ok(
                        (s.runtime.links[&(payer, payee)].injected_sent() > sent_before)
                            .then_some(()),
                    )
                })?;
                flood.heal(&mut self.runtime);
                for _ in 0..25 {
                    self.step()?;
                }
                ensure!(
                    !self.runtime.nodes.borrow()[payee]
                        .pending_channels
                        .contains(&forged_id)
                        && self.runtime.channel(payee, &forged_id).is_none(),
                    "chaos CH-03 VIOLATION: excessive commitment_fee_rate={excessive_rate} accepted"
                );
                self.coverage
                    .hit("chaos_ch03_excessive_commitment_fee_rate");
            }
        }

        // 2. CH-04: open a dedicated CKB channel between core[0] and core[1], initiate shutdown
        //    from core[1], inject an oversized peer ShutdownV2 from core[0], verify rejection,
        //    then close cleanly via real cooperative shutdown to prove recovery.
        let (peer_a, peer_b) = (core[0], core[1]);
        if self.runtime.link(peer_a, peer_b) {
            let ch = self
                .open_between(peer_a, peer_b, FUNDING_AMOUNT, 0, false, OpeningFault::None)?
                .channel;
            let st_b = self
                .runtime
                .channel(peer_b, &ch)
                .context("chaos CH-04 channel state")?;
            if let Some(valid_nonce) = st_b
                .session
                .remote_nonce
                .clone()
                .or_else(|| st_b.session.bootstrap_remote_nonce.clone())
            {
                let local_occupied = CellOutput::new_builder()
                    .lock(st_b.get_local_shutdown_script())
                    .build()
                    .occupied_capacity(Capacity::zero())?
                    .as_u64();
                let local_total_ckb = u64::try_from(st_b.to_local_amount)?
                    .checked_add(st_b.local_reserved_ckb_amount)
                    .context("chaos CH-04 total CKB")?;
                let local_available_max_fee = local_total_ckb
                    .checked_sub(local_occupied)
                    .context("chaos CH-04 available fee")?;

                let bh = Fault::BlackholePeer {
                    from: peer_b,
                    to: peer_a,
                    matcher: FrameMatcher::channel(FrameKindFilter::ShutdownV2, ch),
                }
                .inject(&mut self.runtime)?;

                let mut sd_reply = self.runtime.request(peer_b, |reply| {
                    FiberActorCommand::ControlFiberChannel(ChannelCommandWithId {
                        channel_id: ch,
                        command: ChannelCommand::Shutdown(
                            ShutdownCommand {
                                close_script: None,
                                fee_rate: Some(FeeRate::from_u64(local_available_max_fee)),
                                force: false,
                            },
                            reply,
                        ),
                    })
                })?;
                self.until("chaos CH-04 initiator shutdown", |_| {
                    receive(&mut sd_reply)?
                        .transpose()
                        .map_err(|e| anyhow::anyhow!("{e}"))
                })?;
                self.until("chaos CH-04 local_shutdown_info set", |s| {
                    Ok(s.runtime
                        .channel(peer_b, &ch)
                        .is_some_and(|st| st.local_shutdown_info.is_some())
                        .then_some(()))
                })?;

                let oversized_len = rng.random_range(1_500..=2_500);
                let oversized_script = Script::new_builder()
                    .args(vec![0xAAu8; oversized_len].pack())
                    .build();
                let forged_sd = ShutdownV2 {
                    channel_id: ch,
                    close_script: oversized_script,
                    fee_rate: 0,
                    closing_nonce: valid_nonce,
                };
                let sent_before = self.runtime.links[&(peer_a, peer_b)].injected_sent();
                let flood = Fault::FloodWire {
                    from: peer_a,
                    to: peer_b,
                    actions: vec![crate::host::InjectedWireAction::SendFrame(
                        FiberMessage::shutdown_v2(forged_sd),
                    )],
                    allow_malformed_disconnect: false,
                }
                .inject(&mut self.runtime)?;
                self.until("chaos CH-04 forged ShutdownV2 delivered", |s| {
                    Ok(
                        (s.runtime.links[&(peer_a, peer_b)].injected_sent() > sent_before)
                            .then_some(()),
                    )
                })?;
                flood.heal(&mut self.runtime);
                for _ in 0..25 {
                    self.step()?;
                }
                let after = self
                    .runtime
                    .channel(peer_b, &ch)
                    .context("chaos CH-04 state after forged ShutdownV2")?;
                ensure!(
                    after.remote_shutdown_info.is_none()
                        && after
                            .session
                            .closing
                            .as_ref()
                            .and_then(|c| c.response.as_ref())
                            .is_none(),
                    "chaos CH-04 VIOLATION: oversized peer ShutdownV2 (args={oversized_len}) accepted"
                );
                bh.heal(&mut self.runtime);

                // Briefly cycle the peer link so `ChannelReestablishV2` replays `peer_b`'s
                // previously blackholed `ShutdownV2` to `peer_a` and the channel cooperatively
                // closes cleanly on-chain, proving rejection of the forged frame did not wedge it.
                let disc = Fault::Disconnect(peer_a, peer_b).inject(&mut self.runtime)?;
                self.step()?;
                disc.heal(&mut self.runtime);
                self.until("chaos CH-04 channel cooperatively closes cleanly", |s| {
                    if s.runtime.elapsed().as_millis().is_multiple_of(50) {
                        s.scan_onchain([peer_a, peer_b])?;
                    }
                    Ok([peer_a, peer_b]
                        .into_iter()
                        .all(|n| {
                            s.runtime
                                .channel(n, &ch)
                                .is_some_and(|st| matches!(st.state, ChannelState::Closed(_)))
                        })
                        .then_some(()))
                })?;
                self.coverage.hit("chaos_ch04_oversized_peer_close_script");
            }
        }

        Ok(())
    }
}

fn link(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}
