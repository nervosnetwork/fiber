use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use fnn::fiber::{FiberActorCommand, Hash256};
use fnn::simulation;

use rand::seq::{IndexedRandom, IteratorRandom, SliceRandom};
use rand::{rngs::StdRng, Rng, SeedableRng};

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

/// Seed-selected concurrency tier scaling `peak_inflight` dynamically across `20..=2000`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::scenario) enum ConcurrencyTier {
    Normal,
    High,
    Burst,
    Extreme,
}

impl ConcurrencyTier {
    pub(in crate::scenario) fn from_seed(seed: u64) -> Self {
        let mut rng = domain_rng(seed, b"conctier");
        match rng.random_range(0..100) {
            0..=34 => Self::Normal,
            35..=64 => Self::High,
            65..=84 => Self::Burst,
            _ => Self::Extreme,
        }
    }

    pub(in crate::scenario) fn tcp_capacity(self) -> usize {
        match self {
            Self::Normal => 512,
            Self::High => 1024,
            Self::Burst => 2048,
            Self::Extreme => 4096,
        }
    }

    fn core_channels_per_link(self) -> usize {
        match self {
            Self::Normal => 2,
            Self::High => 2,
            Self::Burst => 2,
            Self::Extreme => 4,
        }
    }

    fn expansion_channels_per_link(self) -> usize {
        match self {
            Self::Normal | Self::High => 1,
            Self::Burst => 2,
            Self::Extreme => 4,
        }
    }

    fn planned_orders(self, seed: u64, base_payments: usize) -> usize {
        let mut rng = domain_rng(seed, b"concsize");
        match self {
            Self::Normal => base_payments.max(64),
            Self::High => rng.random_range(185..=260).max(base_payments),
            Self::Burst => rng.random_range(380..=780).max(base_payments),
            Self::Extreme => rng.random_range(1550..=2100).max(base_payments),
        }
    }

    fn submit_rate_per_tick(self) -> usize {
        match self {
            Self::Normal => 6,
            Self::High => 16,
            Self::Burst => 32,
            Self::Extreme => 80,
        }
    }

    fn hold_ratio(self) -> (u32, u32) {
        match self {
            Self::Normal => (1, 3),
            Self::High => (11, 20),
            Self::Burst => (3, 4),
            Self::Extreme => (19, 20),
        }
    }

    fn release_barrier_slack(self) -> usize {
        match self {
            Self::Normal => 20,
            Self::High => 35,
            Self::Burst => 60,
            Self::Extreme => 120,
        }
    }
}

/// The seeded peer graph contains a two-path core and two peers for each added node.
pub(crate) struct Topology {
    pub(crate) links: Vec<(usize, usize)>,
    pub(super) core: [usize; 4],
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
        let concurrency_tier = if fault_policy == RandomFaultPolicy::Continuous
            && payments >= 32
            && !crate::shrink::is_filtered()
        {
            ConcurrencyTier::from_seed(seed)
        } else {
            ConcurrencyTier::Normal
        };
        if continuous {
            let fault_profile = FaultProfile::from_seed(seed);
            self.coverage
                .hit(format!("swarm_profile:{fault_profile:?}"));
            self.coverage
                .hit(format!("swarm_concurrency_tier:{concurrency_tier:?}"));
            self.runtime.note(format_args!(
                "swarm fault profile={fault_profile:?} concurrency_tier={concurrency_tier:?}"
            ));
        }
        if fault_policy == RandomFaultPolicy::Continuous {
            self.runtime.chain.enable_tx_mutator(seed);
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
        let core_channels = if fault_policy == RandomFaultPolicy::Continuous
            && payments >= 32
            && !crate::shrink::is_filtered()
        {
            concurrency_tier.core_channels_per_link()
        } else {
            1
        };
        let expansion_channels = if fault_policy == RandomFaultPolicy::Continuous
            && payments >= 32
            && !crate::shrink::is_filtered()
        {
            concurrency_tier.expansion_channels_per_link()
        } else {
            1
        };
        let mut edges = self.random_fund(
            core_links.map(|(from, to)| (from, to, FUNDING_AMOUNT)),
            &mut funding_txs,
            None,
            core_channels,
        )?;
        self.runtime.sync_gossip()?;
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
        edges.extend(self.random_fund(expansion, &mut funding_txs, batch, expansion_channels)?);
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
                                    tlc_expiry_delta: Some(
                                        fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA
                                            - (1 + u64::from(seed as u16 % 60)) * 1_000,
                                    ),
                                    tlc_minimum_value: Some(1),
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
        let mut distinct_fault_categories = 0;
        let mut peak = 0;
        let mut planned_orders = payments;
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

            let scaled_continuous = fault_policy == RandomFaultPolicy::Continuous
                && payments >= 32
                && !crate::shrink::is_filtered();
            planned_orders = if scaled_continuous {
                concurrency_tier.planned_orders(seed, payments)
            } else {
                payments
            };
            let submit_rate = concurrency_tier.submit_rate_per_tick();
            let high_tier = matches!(
                concurrency_tier,
                ConcurrencyTier::Burst | ConcurrencyTier::Extreme
            );
            let mut orders = Vec::with_capacity(planned_orders);
            let mut start = 0;
            let mut hot_edge_indices: BTreeSet<usize> = BTreeSet::new();
            let mut osc_indices: BTreeSet<usize> = BTreeSet::new();
            let mut osc_pair: Option<(usize, usize)> = None;
            let mut wave_hot_link: Option<(usize, usize)> = None;
            let mut wave_hot_count: usize = 0;
            if scaled_continuous {
                let mut mpp_large_budget = if high_tier { 2usize } else { 4usize };
                // Pick a hot-edge for 125-TLC per-channel saturation (High/Burst/Extreme) and
                // a distinct oscillation link for `FUNDING_AMOUNT / 4` liquidity bounces.
                let mut link_counts: std::collections::BTreeMap<(usize, usize), usize> =
                    std::collections::BTreeMap::new();
                for e in &edges {
                    *link_counts.entry(link(e.sender, e.receiver)).or_default() += 1;
                }
                let hot_edge = if matches!(
                    concurrency_tier,
                    ConcurrencyTier::Normal
                        | ConcurrencyTier::High
                        | ConcurrencyTier::Burst
                        | ConcurrencyTier::Extreme
                ) {
                    edges
                        .iter()
                        .filter(|e| {
                            self.runtime
                                .channel(e.sender, &e.channel)
                                .is_some_and(|st| st.get_local_balance() >= FUNDING_AMOUNT / 2)
                                && (concurrency_tier != ConcurrencyTier::Normal
                                    || self
                                        .runtime
                                        .channel(e.receiver, &e.channel)
                                        .is_some_and(|st| {
                                            st.get_local_balance() >= FUNDING_AMOUNT / 2
                                        }))
                        })
                        .min_by_key(|e| {
                            (
                                link_counts
                                    .get(&link(e.sender, e.receiver))
                                    .copied()
                                    .unwrap_or(1),
                                e.channel,
                            )
                        })
                        .map(|e| {
                            let ch_cnt = link_counts
                                .get(&link(e.sender, e.receiver))
                                .copied()
                                .unwrap_or(1);
                            let bidir = self
                                .runtime
                                .channel(e.receiver, &e.channel)
                                .is_some_and(|st| st.get_local_balance() >= FUNDING_AMOUNT / 2);
                            let outpoint = self
                                .runtime
                                .channel(e.sender, &e.channel)
                                .and_then(|st| st.get_funding_transaction_outpoint());
                            (e.sender, e.receiver, ch_cnt, bidir, outpoint)
                        })
                } else {
                    None
                };
                let hot_link = hot_edge.as_ref().map(|(u, v, ..)| link(*u, *v));
                let hot_fwd_count = hot_edge.as_ref().map_or(0, |(_, _, ch_cnt, _, outpoint)| {
                    if concurrency_tier == ConcurrencyTier::Normal {
                        14
                    } else if outpoint.is_some() {
                        fnn::fiber::channel::MAX_TLC_NUMBER_IN_FLIGHT as usize + 15
                    } else {
                        fnn::fiber::channel::MAX_TLC_NUMBER_IN_FLIGHT as usize * ch_cnt + 25
                    }
                });
                let hot_rev_count = hot_edge.as_ref().map_or(0, |(_, _, ch_cnt, bidir, outpoint)| {
                    if !*bidir {
                        0
                    } else if concurrency_tier == ConcurrencyTier::Normal {
                        14
                    } else if outpoint.is_some() {
                        16
                    } else {
                        16 * ch_cnt
                    }
                });
                let hot_count = (hot_fwd_count + hot_rev_count)
                    .min(planned_orders.saturating_sub(24));
                let mpp_burst_start = hot_count;
                let mpp_burst_len = if !multihop.is_empty() && planned_orders > hot_count + 8 {
                    6usize
                } else {
                    0usize
                };
                let mpp_burst_tick = (hot_count / submit_rate) + 2;
                wave_hot_link = hot_link;
                wave_hot_count = hot_count;
                osc_pair = edges
                    .iter()
                    .find(|e| {
                        Some(link(e.sender, e.receiver)) != hot_link
                            && self
                                .runtime
                                .channel(e.sender, &e.channel)
                                .is_some_and(|st| st.get_local_balance() >= FUNDING_AMOUNT * 3 / 4)
                    })
                    .map(|e| (e.sender, e.receiver));

                let mut hot_rev_sent = 0usize;
                for index in 0..planned_orders {
                    let payment = if let Some((hot_from, hot_to, _ch_cnt, bidir, hot_outpoint)) =
                        hot_edge.as_ref().filter(|_| index < hot_count)
                    {
                        let (hot_from, hot_to, bidir) = (*hot_from, *hot_to, *bidir);
                        hot_edge_indices.insert(index);
                        // Pin all hot-edge orders (140 forward + 16 reverse) to the single
                        // `hot_outpoint` so `MAX_TLC_NUMBER_IN_FLIGHT = 125` and bidirectional
                        // >=10/<>=10 TLC saturation both fire reliably regardless of `ch_cnt`.
                        let (from, to) = if bidir
                            && hot_rev_sent < hot_rev_count
                            && ((concurrency_tier == ConcurrencyTier::Normal && index % 2 == 1)
                                || (concurrency_tier != ConcurrencyTier::Normal && index % 8 == 7))
                        {
                            hot_rev_sent += 1;
                            (hot_to, hot_from)
                        } else {
                            (hot_from, hot_to)
                        };
                        let amount = workload.random_range(100_000..300_000);
                        let mut p = order(index / submit_rate, from, to, Kind::Direct, amount);
                        // Forbid 2-hop/3-hop detours (all relays charge RELAY_FEE_PPM=1000) so
                        // hot-edge orders genuinely saturate `MAX_TLC_NUMBER_IN_FLIGHT = 125`.
                        p.max_fee_amount = Some(0);
                        p.pinned_channel_outpoint = hot_outpoint.clone();
                        p
                    } else if index >= mpp_burst_start && index < mpp_burst_start + mpp_burst_len {
                        let slot = index - mpp_burst_start;
                        // Size the first 4 burst slots on the core diamond diagonals `(a, d)`,
                        // `(d, a)`, `(b, c)`, `(c, b)` at `FUNDING_AMOUNT * 11 / 10` (> any single
                        // channel's capacity) so pathfinder genuinely splits into >=2 concurrent
                        // MPP shards across disjoint paths instead of collapsing onto 1 edge.
                        let core_diagonals = [(a, d), (d, a), (b, c), (c, b)];
                        if slot < core_diagonals.len() {
                            let (from, to) = core_diagonals[slot];
                            order(mpp_burst_tick, from, to, Kind::Mpp, FUNDING_AMOUNT * 11 / 10)
                        } else {
                            let (from, to) = multihop[slot % multihop.len()];
                            let amount = workload.random_range(350_000..850_000);
                            order(mpp_burst_tick, from, to, Kind::Mpp, amount)
                        }
                    } else if high_tier && workload.random_ratio(4, 5) {
                        let (from, to) = direct[index % direct.len()];
                        let amount = workload.random_range(100_000..1_000_000);
                        order(index / submit_rate, from, to, Kind::Direct, amount)
                    } else {
                        let mut p =
                            sample_order(index, &mut workload, &direct, &multihop, &deep_multihop);
                        p.tick = index / submit_rate;
                        if p.amount == MPP_AMOUNT {
                            if mpp_large_budget > 0 {
                                mpp_large_budget -= 1;
                            } else {
                                p.amount = workload.random_range(100_000..1_000_000);
                            }
                        }
                        p
                    };
                    orders.push(payment);
                }
                start = orders.last().map_or(0, |o| o.tick);
                // Overlay 8 large asymmetric `FUNDING_AMOUNT / 4` liquidity-oscillation bounces
                // (4x a->b, 4x b->a) onto non-hot-edge indices spread across the wave.
                if let Some((osc_a, osc_b)) = osc_pair {
                    let osc_start = mpp_burst_start + mpp_burst_len;
                    let osc_candidates: Vec<usize> = (osc_start..orders.len()).collect();
                    let bounce_count = 8.min(osc_candidates.len());
                    if bounce_count >= 2 {
                        let step = (osc_candidates.len() / bounce_count).max(1);
                        for k in 0..bounce_count {
                            let idx = osc_candidates[(k * step).min(osc_candidates.len() - 1)];
                            let (from, to) = if k < bounce_count / 2 {
                                (osc_a, osc_b)
                            } else {
                                (osc_b, osc_a)
                            };
                            let osc_tick = k * (start.max(16) / bounce_count).max(2);
                            orders[idx] =
                                order(osc_tick, from, to, Kind::Direct, FUNDING_AMOUNT / 4);
                            osc_indices.insert(idx);
                        }
                    }
                }
            } else {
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
                    start =
                        orders.last().expect("nonempty wave").tick + workload.random_range(4..=12);
                }
            }
            let release_barrier_tick = if scaled_continuous {
                Some(start + concurrency_tier.release_barrier_slack())
            } else {
                None
            };
            let mut hold_rng = StdRng::seed_from_u64(seed ^ 0x686f_6c64_7761_7665);
            let mut amountless_rng = StdRng::seed_from_u64(seed ^ 0x616d_746c_6573_7331);
            let mut variant_rng = StdRng::seed_from_u64(seed ^ 0x7661_7269_616e_7433);
            for order in &mut orders {
                // Mix ~25% amountless (`amount: None`) invoices across single-path and MPP
                // orders (both immediate and manual hold) so random seeds naturally exercise
                // payer-supplied `SendPaymentCommand::amount` under force-closes and restarts.
                if amountless_rng.random_ratio(1, 4) {
                    order.amountless = true;
                }
                if variant_rng.random_ratio(1, 3) {
                    order.hash_algorithm = fnn::fiber::HashAlgorithm::Sha256;
                }
                if variant_rng.random_ratio(1, 4) {
                    order.with_custom_records = true;
                }
                if variant_rng.random_ratio(1, 4) {
                    order.tlc_expiry_limit =
                        Some(fnn::fiber::config::MAX_PAYMENT_TLC_EXPIRY_LIMIT - 60_000);
                    order.timeout = Some(600);
                }
            }
            if fault_policy == RandomFaultPolicy::Continuous {
                let (hold_num, hold_den) = if scaled_continuous {
                    concurrency_tier.hold_ratio()
                } else {
                    (1, 4)
                };
                let mut expire_indices: BTreeSet<usize> = BTreeSet::new();
                if !orders.is_empty() {
                    // Guarantee >=4 `Kind::Direct` Expire orders covering early ticks (empty TLC
                    // slots, pre-chaos in Extreme) plus mid-wave ticks, excluding osc_indices.
                    let early_limit = direct.len().min(orders.len());
                    for (idx, o) in orders.iter().enumerate().take(early_limit) {
                        if expire_indices.len() >= 2 {
                            break;
                        }
                        if o.kind == Kind::Direct && !osc_indices.contains(&idx) {
                            expire_indices.insert(idx);
                        }
                    }
                    let mut rest_direct: Vec<usize> = orders
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, o)| {
                            (o.kind == Kind::Direct
                                && !osc_indices.contains(&idx)
                                && !expire_indices.contains(&idx))
                            .then_some(idx)
                        })
                        .collect();
                    rest_direct.shuffle(&mut hold_rng);
                    for idx in rest_direct.into_iter().take(4) {
                        expire_indices.insert(idx);
                    }
                }
                for (idx, order) in orders.iter_mut().enumerate() {
                    // Liquidity-oscillation bounces stay immediate so they actually shift settled
                    // balances back and forth under live chaos.
                    if osc_indices.contains(&idx) {
                        continue;
                    }
                    // `HoldAction::Expire` never releases its TLC early, so omit
                    // `release_after_tick` and trigger telemetry 2 ticks after `Received`.
                    if expire_indices.contains(&idx) {
                        order.hold = Some(HoldPlan {
                            action: HoldAction::Expire,
                            delay_ticks: 2,
                            release_after_tick: None,
                        });
                        continue;
                    }
                    // Hot-edge burst orders are forced to hold until `release_barrier_tick` so
                    // they pile up simultaneously to saturate `MAX_TLC_NUMBER_IN_FLIGHT = 125`.
                    if hot_edge_indices.contains(&idx) {
                        let action = if hold_rng.random_ratio(3, 4) {
                            HoldAction::Settle
                        } else {
                            HoldAction::Cancel
                        };
                        order.hold = Some(HoldPlan {
                            action,
                            delay_ticks: hold_rng.random_range(2..=10),
                            release_after_tick: release_barrier_tick,
                        });
                        continue;
                    }
                    // Mix manual hold invoices (Settle / Cancel / Expire) directly into the live
                    // continuous chaos wave so crashes, partitions, SQLite faults, clock skew,
                    // and PausePoints compose with hold-invoice recovery organically.
                    if hold_rng.random_ratio(hold_num, hold_den) {
                        let action = match hold_rng.random_range(0..4) {
                            0..=1 => HoldAction::Settle,
                            2 => HoldAction::Cancel,
                            _ if !high_tier => HoldAction::Expire,
                            _ => HoldAction::Settle,
                        };
                        order.hold = Some(HoldPlan {
                            action,
                            delay_ticks: if action == HoldAction::Expire {
                                2
                            } else {
                                hold_rng.random_range(2..=15)
                            },
                            release_after_tick: if action == HoldAction::Expire {
                                None
                            } else {
                                release_barrier_tick
                            },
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
                                (o.kind == Kind::Direct
                                    && o.hold.is_none()
                                    && !osc_indices.contains(&idx)
                                    && edges
                                        .iter()
                                        .any(|e| e.sender == o.from && e.receiver == o.to))
                                .then_some(idx)
                            })
                            .collect();
                        if direct_candidates.is_empty() {
                            direct_candidates = orders
                                .iter()
                                .enumerate()
                                .filter_map(|(idx, o)| {
                                    (o.kind == Kind::Direct
                                        && o.hold.is_none()
                                        && !osc_indices.contains(&idx))
                                    .then_some(idx)
                                })
                                .collect();
                        }
                        direct_candidates.shuffle(&mut hold_rng);
                        for (early_assigned, idx) in direct_candidates.into_iter().enumerate() {
                            if direct_count >= min_direct_per_action {
                                break;
                            }
                            let immediate_trigger =
                                matches!(action, HoldAction::Expire | HoldAction::Cancel)
                                    && early_assigned < 2
                                    || (action == HoldAction::Expire)
                                    || (concurrency_tier == ConcurrencyTier::Normal
                                        && early_assigned < 2);
                            orders[idx].hold = Some(HoldPlan {
                                action,
                                delay_ticks: if immediate_trigger {
                                    2
                                } else {
                                    hold_rng.random_range(2..=10)
                                },
                                release_after_tick: if immediate_trigger {
                                    None
                                } else {
                                    release_barrier_tick
                                },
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
                                    release_after_tick: release_barrier_tick,
                                });
                            }
                        }
                    }
                    // Guarantee >= 3 early-trigger `HoldAction::Cancel` orders (`release_after_tick: None`)
                    // preferring non-hot-edge orders so `chaos_wave_manual_hold_cancel` is never starved
                    // by barrier delays, hot-edge saturation, or `InWaveConflictRpcState`.
                    let mut early_cancels = orders
                        .iter()
                        .filter(|o| {
                            o.hold.is_some_and(|h| {
                                h.action == HoldAction::Cancel && h.release_after_tick.is_none()
                            })
                        })
                        .count();
                    for prefer_non_hot in [true, false] {
                        for (idx, o) in orders.iter_mut().enumerate() {
                            if early_cancels >= 3 {
                                break;
                            }
                            if prefer_non_hot && hot_edge_indices.contains(&idx) {
                                continue;
                            }
                            if o.kind == Kind::Direct
                                && o.hold.is_some_and(|h| {
                                    h.action == HoldAction::Cancel
                                        && h.release_after_tick.is_some()
                                })
                            {
                                o.hold = Some(HoldPlan {
                                    action: HoldAction::Cancel,
                                    delay_ticks: 2,
                                    release_after_tick: None,
                                });
                                early_cancels += 1;
                            }
                        }
                    }
                    // Also guarantee >= 2 early-trigger multihop `HoldAction::Cancel` orders
                    // so `ForwardRemoveFail` is exercised mid-wave right after `hot_ramp_ticks`.
                    let early_release_tick = match concurrency_tier {
                        ConcurrencyTier::Extreme => Some(start / 2 + 4),
                        ConcurrencyTier::Burst => Some(
                            ((wave_hot_count / submit_rate.max(1)) + 6)
                                .min(start / 2)
                                .max(10)
                                + 4,
                        ),
                        _ => None,
                    };
                    let mut early_multihop_cancels = orders
                        .iter()
                        .filter(|o| {
                            o.kind == Kind::Multihop
                                && o.hold.is_some_and(|h| {
                                    h.action == HoldAction::Cancel && h.release_after_tick.is_none()
                                })
                        })
                        .count();
                    for o in &mut orders {
                        if early_multihop_cancels >= 2 {
                            break;
                        }
                        if o.kind == Kind::Multihop
                            && o.hold.is_some_and(|h| {
                                h.action == HoldAction::Cancel && h.release_after_tick.is_some()
                            })
                        {
                            o.hold = Some(HoldPlan {
                                action: HoldAction::Cancel,
                                delay_ticks: 2,
                                release_after_tick: early_release_tick,
                            });
                            early_multihop_cancels += 1;
                        }
                    }
                }
            }
            let orders = crate::shrink::filter_payment_orders(orders);
            let mut batch = self.prepare_payments(orders, &mut invoices, &mut ledger)?;
            let mut chaos = self.chaos.take().unwrap_or_else(|| {
                Chaos::new(seed)
                    .with_adversarial(seed)
                    .with_storage_chaos(seed)
            });
            let now = self.runtime.elapsed();
            let tail_ticks = match concurrency_tier {
                ConcurrencyTier::Normal => 40,
                ConcurrencyTier::High => 60,
                ConcurrencyTier::Burst => 100,
                ConcurrencyTier::Extreme => 180,
            };
            let stop_ticks = release_barrier_tick.unwrap_or(start) + tail_ticks;
            let stop = now + TICK * u32::try_from(stop_ticks)?;
            let hot_ramp_ticks = match concurrency_tier {
                ConcurrencyTier::Extreme => start / 2,
                ConcurrencyTier::Burst => ((wave_hot_count / submit_rate.max(1)) + 14)
                    .min(start / 2)
                    .max(14),
                ConcurrencyTier::High => ((wave_hot_count / submit_rate.max(1)) + 14)
                    .min(start / 2)
                    .max(14),
                ConcurrencyTier::Normal => 10,
            };
            let chaos_start = now + TICK * u32::try_from(hot_ramp_ticks)?;
            chaos.begin_payment_wave(seed, chaos_start, stop, batch.len());
            self.chaos = Some(chaos);
            let mut in_wave_chaos =
                InWaveChaosScheduler::new(seed, &edges, wave_hot_link, hot_ramp_ticks);
            let outcome = self.drive_payment_wave_with_chaos(
                "continuous workload",
                &mut batch,
                &mut [],
                &mut ledger,
                Some(&mut in_wave_chaos),
            )?;
            settled = ledger.check_payments(self, &batch, false)?;
            if let Some((osc_a, osc_b)) = osc_pair {
                let fwd_ok = batch.iter().any(|p| {
                    p.order.from == osc_a
                        && p.order.to == osc_b
                        && p.order.amount == FUNDING_AMOUNT / 4
                        && self.runtime.payment_status(osc_a, p.hash)
                            == Some(fnn::fiber::PaymentStatus::Success)
                });
                let rev_ok = batch.iter().any(|p| {
                    p.order.from == osc_b
                        && p.order.to == osc_a
                        && p.order.amount == FUNDING_AMOUNT / 4
                        && self.runtime.payment_status(osc_b, p.hash)
                            == Some(fnn::fiber::PaymentStatus::Success)
                });
                if fwd_ok && rev_ok {
                    self.coverage.hit("swarm_liquidity_oscillation_settled");
                }
            }
            reconciled = batch.len();
            overlaps = outcome.max_concurrent_faults;
            distinct_fault_categories = outcome.distinct_fault_categories;
            peak = outcome.peak;
            if fault_policy == RandomFaultPolicy::Continuous
                && payments >= 16
                && !crate::shrink::is_filtered()
            {
                let min_overlap: usize = std::env::var("FIBER_DST_MIN_FAULT_OVERLAP")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(3);
                let min_categories: usize = std::env::var("FIBER_DST_MIN_FAULT_CATEGORIES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(4);
                ensure!(
                    overlaps >= min_overlap,
                    "chaos concurrency gate failed: max_concurrent_faults={overlaps} < {min_overlap} (distinct_fault_categories={distinct_fault_categories}, peak_inflight={peak})"
                );
                ensure!(
                    distinct_fault_categories >= min_categories,
                    "chaos diversity gate failed: distinct_fault_categories={distinct_fault_categories} < {min_categories} (max_concurrent_faults={overlaps}, peak_inflight={peak})"
                );
            }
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
                let orders = crate::shrink::filter_payment_orders(orders);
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
                    let mut in_wave_chaos = InWaveChaosScheduler::new(seed, &edges, None, 0);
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
        let mut udt_deferred_breach_pair: Option<(usize, usize)> = None;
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
            }
            let public_nodes: Vec<usize> = (0..topology.nodes).collect();
            self.verify_lsp_indexes(&public_nodes, &lsp_state.tenant_ids)?;
        }
        if continuous {
            // Exercise UDT multi-hop channels, relay crash recovery, hold-invoice cancel, and 2
            // close variants unconditionally on every continuous seed (independent of LSP flag).
            let _udt = self.run_udt_multihop_workload(seed, [a, b, d], true)?;
            if StdRng::seed_from_u64(seed ^ 0x7564_745f_6663_7365).random_range(0..4u8) == 2 {
                udt_deferred_breach_pair = Some((a, b));
            }
        }
        if continuous {
            let mut post_rng = StdRng::seed_from_u64(seed ^ 0x0072_6576_6965_7731);
            let mut excluded = vec![edge.channel];
            // Run non-destructive live-mesh probes BEFORE destructive close/reorg probes so
            // self_payment, 2-hop trampoline, keysend, and invoiceless preimage probes observe
            // intact multi-hop mesh liquidity.
            self.run_swarm_m3_variant_diversification(&edges, topology.core, seed, lsp)?;
            self.run_random_bug20_preimage_oracle_probe(seed, &edges)?;
            self.run_random_manual_hold_and_relay_collision(&edges, &excluded, &mut post_rng)?;
            self.run_random_abandon_channel_restart(topology.nodes, links, &mut post_rng)?;
            self.run_wave_opening_cut(seed)?;
            if let Some(coop_ch) =
                self.run_random_coop_close_reorg(&edges, links, &excluded, &mut post_rng)?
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
            self.run_random_double_adjacent_force_close(
                &edges,
                topology.core,
                &excluded,
                &mut post_rng,
            )?;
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
            self.run_random_midhop_dynamic_channel_update_probe(
                &edges,
                &excluded,
                topology.core,
                &mut ch_hold_rng,
            )?;
            self.run_random_adversarial_gossip_chaos(seed)?;
            self.run_random_bug28_and_bug29_mpp_probes(seed, topology.core)?;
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
            self.run_seeded_superseded_multi_tlc_probe(seed)?;
            if let Some(udt_breach_pair) = udt_deferred_breach_pair {
                self.udt_revoked_commitment_breach_on(
                    seed ^ 0x5345_4546,
                    udt_breach_pair.0,
                    udt_breach_pair.1,
                )?;
            }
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

        ensure!(
            reconciled <= planned_orders,
            "reconciled {reconciled} exceeded workload {planned_orders}"
        );
        if self.runtime.chain.tx_mutator().is_enabled() {
            let stats = self.runtime.chain.tx_mutator_stats();
            for (kind, count) in &stats.by_kind_accepted {
                for _ in 0..*count {
                    self.coverage.hit(format!("tx_mutator:{kind}"));
                }
            }
            self.runtime.note(format_args!(
                "tx_mutator summary attempted={} accepted={} rejected={} accepted_kinds={:?} rejected_kinds={:?}",
                stats.attempted,
                stats.contract_accepted,
                stats.contract_rejected,
                stats.by_kind_accepted,
                stats.by_kind_rejected
            ));
            ensure!(
                stats.contract_accepted > 0,
                "tx_mutator enabled but recorded 0 contract-accepted mutations (attempted={}, rejected={})",
                stats.attempted,
                stats.contract_rejected
            );
        }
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
                "random reconciled workload={reconciled} planned_orders={planned_orders} concurrency_tier={concurrency_tier:?} successful={settled} phases={phases} fault_overlaps={overlaps} distinct_fault_categories={distinct_fault_categories} peak_inflight={peak} recovery_probes={} lsp_payments={} lsp_succeeded={} lsp_concurrent={} lsp_cancelled={} lsp_long_offline={} lsp_crashes={} lsp_node_crashes={} lsp_sdk_faults={} lsp_token_refreshes={} lsp_closing_sigs={} lsp_duplicates={} lsp_responses_dropped={} lsp_self_funded_watchtower={}",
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
                "random reconciled workload={reconciled} planned_orders={planned_orders} concurrency_tier={concurrency_tier:?} successful={settled} phases={phases} fault_overlaps={overlaps} distinct_fault_categories={distinct_fault_categories} peak_inflight={peak} recovery_probes={}",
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
        channels_per_link: usize,
    ) -> Result<Vec<Edge>> {
        let mut edges = Vec::new();
        for (index, (from, to, amount)) in orders.into_iter().enumerate() {
            if batch.as_ref().is_some_and(|(slot, _)| *slot == index) {
                let (_, rng) = batch.take().expect("selected parallel funding slot");
                let count = rng.random_range(2..=6).max(channels_per_link);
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
            if channels_per_link > 1 {
                let orders: Vec<_> = (0..channels_per_link)
                    .map(|slot| {
                        let (opener, acceptor) = if slot % 2 == 0 {
                            (from, to)
                        } else {
                            (to, from)
                        };
                        FundingOrder {
                            opener,
                            acceptor,
                            amount,
                            gap_ticks: 1,
                        }
                    })
                    .collect();
                let funded =
                    self.parallel_funding(orders, BatchFault::None, RELAY_FEE_PPM, funding_txs)?;
                if !funded.is_empty() {
                    edges.extend(funded);
                    continue;
                }
            }
            let inject_ckb = index == 0 && self.chaos.is_none();
            let fault = if inject_ckb {
                OpeningFault::CkbOutage
            } else {
                OpeningFault::None
            };
            let max_attempts = if self.chaos.is_some() { 3 } else { 1 };
            let mut attempt = 0;
            let edge = loop {
                attempt += 1;
                match self
                    .open_between(from, to, amount, RELAY_FEE_PPM, true, fault)
                    .with_context(|| format!("opening {}-{}", NAMES[from], NAMES[to]))
                {
                    Ok(edge) => break edge,
                    Err(err)
                        if attempt < max_attempts
                            && err.chain().any(|c| {
                                let msg = c.to_string();
                                msg.contains("funding aborted on both endpoints")
                                    || msg.contains("timed out waiting for acceptance request")
                                    || msg.contains("timed out waiting for quiet initial TCP connection")
                            }) =>
                    {
                        self.runtime.note(format_args!(
                            "random single open {}-{} interrupted under chaos (attempt {attempt}/{max_attempts}): {err:#}; retrying",
                            NAMES[from], NAMES[to]
                        ));
                    }
                    Err(err) => return Err(err),
                }
            };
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
        hash_algorithm: fnn::fiber::HashAlgorithm::CkbHash,
        with_custom_records: false,
        tlc_expiry_limit: None,
        timeout: None,
        max_fee_amount: None,
        pinned_channel_outpoint: None,
    }
}

pub(super) fn link(a: usize, b: usize) -> (usize, usize) {
    (a.min(b), a.max(b))
}
