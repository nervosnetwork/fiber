use std::collections::{BTreeSet, VecDeque};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use fnn::fiber::{FiberActorCommand, Hash256};
use fnn::simulation;

use rand::seq::{IndexedRandom, IteratorRandom, SliceRandom};
use rand::Rng;

use crate::host::{TcpFault, NAMES};
use crate::prng::SimPrng;

use crate::scenario::faults::{
    long_delay_rng, sample_long_delay, schedule_fault_windows, Chaos, Fault, FaultProfile,
    FaultWindow,
};
use crate::scenario::funding::{BatchFault, FundingOrder, OpeningFault};
use crate::scenario::{domain_rng, RandomFaultPolicy, TICK};

use super::config::{SwarmConfig, TopologyFamily};
use super::workload::{ReactiveChurnAction, WorkloadEngine};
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
            Self::Normal => base_payments.max(192),
            Self::High => rng.random_range(185..=260).max(base_payments),
            Self::Burst => rng.random_range(380..=780).max(base_payments),
            Self::Extreme => rng.random_range(1550..=2100).max(base_payments),
        }
    }

    fn submit_rate_per_tick(self) -> usize {
        match self {
            Self::Normal => 12,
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

/// Seeded peer graph supporting 5 distinct topology families (`Line`, `Star`, `Ring`,
/// `DiamondMesh`, `RandomConnected`) across `2..=10` nodes.
pub(crate) struct Topology {
    pub(crate) links: Vec<(usize, usize)>,
    pub(super) core: [usize; 4],
    pub(crate) family: TopologyFamily,
    has_diamond_core: bool,
    nodes: usize,
}

impl Topology {
    #[allow(dead_code)]
    pub(crate) fn generate(seed: u64) -> Self {
        let cfg = SwarmConfig::from_seed(seed, crate::harness::EPOCH.as_millis() as u64, true);
        Self::generate_with_family(seed, cfg.topology_family)
    }

    pub(crate) fn generate_with_family(seed: u64, family: TopologyFamily) -> Self {
        let mut rng = SimPrng::from_seed(seed).fork("topology_graph");
        let nodes = family.node_count().clamp(2, NAMES.len());
        let mut labels: Vec<usize> = (0..nodes).collect();
        rng.shuffle(&mut labels);

        let mut links: Vec<(usize, usize)> = Vec::new();
        let (core, has_diamond_core) = match family {
            TopologyFamily::DiamondMesh(_) if nodes >= 4 => {
                let [a, b, c, d] = [labels[0], labels[1], labels[2], labels[3]];
                links.extend([link(a, b), link(a, c), link(b, d), link(c, d)]);
                for (index, &node) in labels.iter().enumerate().skip(4) {
                    let mut chosen = BTreeSet::new();
                    while chosen.len() < 2.min(index) {
                        chosen.insert(labels[rng.index(index)]);
                    }
                    for peer in chosen {
                        links.push(link(node, peer));
                    }
                }
                ([a, b, c, d], true)
            }
            TopologyFamily::Line(_) => {
                for pair in labels.windows(2) {
                    links.push(link(pair[0], pair[1]));
                }
                let core = [
                    labels[0],
                    labels[1 % nodes],
                    labels[2 % nodes],
                    labels[nodes - 1],
                ];
                (core, false)
            }
            TopologyFamily::Star(_) => {
                let hub = labels[0];
                for &spoke in &labels[1..] {
                    links.push(link(hub, spoke));
                }
                // Add one cross-spoke chord when >= 4 nodes so multi-path routing can occur too.
                if nodes >= 4 {
                    links.push(link(labels[1], labels[2]));
                }
                let core = [
                    labels[0],
                    labels[1 % nodes],
                    labels[2 % nodes],
                    labels[3 % nodes],
                ];
                (core, false)
            }
            TopologyFamily::Ring(_) => {
                for i in 0..nodes {
                    links.push(link(labels[i], labels[(i + 1) % nodes]));
                }
                let core = [
                    labels[0],
                    labels[1 % nodes],
                    labels[2 % nodes],
                    labels[3 % nodes],
                ];
                (core, false)
            }
            TopologyFamily::RandomConnected(_) | TopologyFamily::DiamondMesh(_) => {
                // Random spanning tree guarantees 100% connectivity, then add 1..=nodes extra chords.
                for i in 1..nodes {
                    let parent = labels[rng.index(i)];
                    links.push(link(labels[i], parent));
                }
                let extra_target = rng.range_usize(1, nodes);
                let mut attempts = 0;
                while links.len() < (nodes - 1) + extra_target && attempts < nodes * 4 {
                    attempts += 1;
                    let u = labels[rng.index(nodes)];
                    let v = labels[rng.index(nodes)];
                    if u != v {
                        let e = link(u, v);
                        if !links.contains(&e) {
                            links.push(e);
                        }
                    }
                }
                let core = [
                    labels[0],
                    labels[1 % nodes],
                    labels[2 % nodes],
                    labels[3 % nodes],
                ];
                (core, false)
            }
        };
        links.sort_unstable();
        links.dedup();
        Self {
            links,
            core,
            family,
            has_diamond_core,
            nodes,
        }
    }

    pub(crate) fn has_diamond_core(&self) -> bool {
        self.has_diamond_core
    }

    /// Return a real 2-hop chain `[x, y, z]` (`x != z`, `(x, y)` and `(y, z)` both in `self.links`)
    /// so multi-hop UDT/probe workloads work on ALL topology families (`Line`, `Star`, `Ring`,
    /// `DiamondMesh`, `RandomConnected`) whenever `nodes >= 3`.
    pub(crate) fn find_two_hop_triple(&self) -> Option<[usize; 3]> {
        if self.has_diamond_core {
            let [a, b, _, d] = self.core;
            return Some([a, b, d]);
        }
        if self.nodes < 3 {
            return None;
        }
        for y in 0..self.nodes {
            let neighbors: Vec<usize> = self
                .links
                .iter()
                .filter_map(|&(u, v)| {
                    if u == y {
                        Some(v)
                    } else if v == y {
                        Some(u)
                    } else {
                        None
                    }
                })
                .collect();
            if neighbors.len() >= 2 {
                return Some([neighbors[0], y, neighbors[1]]);
            }
        }
        None
    }

    pub(crate) fn lsp_node(&self, seed: u64) -> usize {
        if self.has_diamond_core {
            self.core[domain_rng(seed, b"lsprelay").random_range(1..=2)]
        } else if self.nodes >= 3 {
            // Prefer an interior / hub node with highest degree so LSP sits centrally.
            let mut deg = vec![0usize; self.nodes];
            for &(u, v) in &self.links {
                deg[u] += 1;
                deg[v] += 1;
            }
            let max_deg = deg.iter().copied().max().unwrap_or(1);
            let candidates: Vec<usize> = (0..self.nodes).filter(|&n| deg[n] == max_deg).collect();
            candidates[domain_rng(seed, b"lsprelay").random_range(0..candidates.len())]
        } else {
            self.core[0]
        }
    }

    fn core_and_extra_links(&self) -> [Vec<(usize, usize)>; 2] {
        if self.has_diamond_core {
            let [a, b, c, d] = self.core;
            let core_links = vec![(a, b), (a, c), (b, d), (c, d)];
            let extra_links = self
                .links
                .iter()
                .copied()
                .filter(|(u, v)| !self.core.contains(u) || !self.core.contains(v))
                .collect();
            [core_links, extra_links]
        } else {
            let split = self.links.len().min(4);
            [self.links[..split].to_vec(), self.links[split..].to_vec()]
        }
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
    #[allow(clippy::too_many_arguments)]
    pub(in crate::scenario) fn random(
        &mut self,
        seed: u64,
        topology: &Topology,
        swarm_config: &SwarmConfig,
        payments: usize,
        phases: usize,
        fault_policy: RandomFaultPolicy,
        lsp: bool,
    ) -> Result<()> {
        let root_prng = SimPrng::from_seed(seed);
        let mut setup = root_prng.fork("random_setup");
        let mut workload = root_prng.fork("random_workload");
        let mut faults = root_prng.fork("random_faults");
        let mut invoices = root_prng.fork("random_invoices");
        let mut parallel = root_prng.fork("random_parallel");
        let links = &topology.links;
        let named_links: Vec<_> = links.iter().map(|&(a, b)| (NAMES[a], NAMES[b])).collect();
        self.runtime.note(format_args!(
            "{swarm_config} nodes={} links={named_links:?}",
            topology.nodes
        ));
        self.coverage
            .hit(format!("swarm_topology:{}", topology.family.kind_name()));
        self.coverage.hit(format!(
            "swarm_cache_cap:{}",
            swarm_config.store_channel_cache_capacity
        ));
        for clk in &swarm_config.node_clocks {
            self.coverage
                .hit(format!("swarm_clock_mode:{}", clk.kind_name()));
        }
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
                .with_groce_weights(swarm_config.fault_category_weights)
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
        let [core_links, mut extra_links] = topology.core_and_extra_links();
        extra_links.shuffle(&mut setup);
        let batch = if fault_policy == RandomFaultPolicy::Continuous
            && !extra_links.is_empty()
            && parallel.random_ratio(1, 3)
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
            core_links
                .into_iter()
                .map(|(from, to)| (from, to, FUNDING_AMOUNT)),
            &mut funding_txs,
            None,
            core_channels,
            Some(swarm_config),
            0,
        )?;
        self.runtime.sync_gossip()?;
        if self.chaos.is_none() && topology.has_diamond_core() {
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
        let edge_offset = edges.len();
        edges.extend(self.random_fund(
            expansion,
            &mut funding_txs,
            batch,
            expansion_channels,
            Some(swarm_config),
            edge_offset,
        )?);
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
        // Ensure TLC settlement observation is enabled when neither the diamond-core baseline nor
        // the funding-chaos branch armed it (i.e. non-diamond topologies running without `--chaos`).
        if self.chaos.is_none() && !topology.has_diamond_core() {
            simulation::observe_tlc_settlements();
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
            // Install continuous per-node `NodeSimClock` profiles (Linear ppm drift, Periodic,
            // Step NTP jump, Noisy) derived from `SwarmConfig` across non-LSP nodes plus a
            // backward global NTP step while continuous payments & chaos are active.
            for (node_idx, &clk) in swarm_config.node_clocks.iter().enumerate() {
                if Some(node_idx) != self.runtime.lsp_node {
                    self.set_node_clock(node_idx, clk);
                }
            }
            let skew_node = (0..topology.nodes)
                .find(|&n| Some(n) != self.runtime.lsp_node)
                .unwrap_or(0);
            if swarm_config.node_clocks.get(skew_node)
                == Some(&crate::clock::NodeSimClock::Offset(0))
            {
                let skew_ms = swarm_clock_skew(seed);
                self.set_node_clock_skew(skew_node, skew_ms);
            }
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
                                    || self.runtime.channel(e.receiver, &e.channel).is_some_and(
                                        |st| st.get_local_balance() >= FUNDING_AMOUNT / 2,
                                    ))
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
                    if outpoint.is_some() {
                        fnn::fiber::channel::MAX_TLC_NUMBER_IN_FLIGHT as usize + 15
                    } else {
                        fnn::fiber::channel::MAX_TLC_NUMBER_IN_FLIGHT as usize * ch_cnt + 25
                    }
                });
                let hot_rev_count =
                    hot_edge
                        .as_ref()
                        .map_or(0, |(_, _, ch_cnt, bidir, outpoint)| {
                            if !*bidir {
                                0
                            } else if concurrency_tier == ConcurrencyTier::Normal {
                                18
                            } else if outpoint.is_some() {
                                24
                            } else {
                                24 * ch_cnt
                            }
                        });
                let hot_count =
                    (hot_fwd_count + hot_rev_count).min(planned_orders.saturating_sub(24));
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
                        let (from, to) = if bidir && hot_rev_sent < hot_rev_count && index % 4 == 3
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
                        // On DiamondMesh topologies, size the first 4 burst slots on the core
                        // diamond diagonals `(a, d)`, `(d, a)`, `(b, c)`, `(c, b)` at
                        // `FUNDING_AMOUNT * 11 / 10` (> any single channel's capacity) so
                        // pathfinder genuinely splits into >=2 concurrent MPP shards across
                        // disjoint paths. On non-diamond topologies, sample valid `multihop` pairs.
                        let core_diagonals = [(a, d), (d, a), (b, c), (c, b)];
                        if topology.has_diamond_core() && slot < core_diagonals.len() {
                            let (from, to) = core_diagonals[slot];
                            order(
                                mpp_burst_tick,
                                from,
                                to,
                                Kind::Mpp,
                                FUNDING_AMOUNT * 11 / 10,
                            )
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
                        let mut p = sample_order(
                            index,
                            &mut workload,
                            &direct,
                            &multihop,
                            &deep_multihop,
                            &swarm_config.payment_kind_weights,
                        );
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
                        let mut payment = sample_order(
                            index,
                            &mut workload,
                            &direct,
                            &multihop,
                            &deep_multihop,
                            &swarm_config.payment_kind_weights,
                        );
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
            let mut hold_rng = root_prng.fork("random_hold_wave");
            let mut amountless_rng = root_prng.fork("random_amountless_wave");
            let mut variant_rng = root_prng.fork("random_variant_wave");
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
                                    h.action == HoldAction::Cancel && h.release_after_tick.is_some()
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
                    .with_groce_weights(swarm_config.fault_category_weights)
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
                ConcurrencyTier::Normal => 18,
            };
            let chaos_start = now + TICK * u32::try_from(hot_ramp_ticks)?;
            chaos.begin_payment_wave(seed, chaos_start, stop, batch.len());
            self.chaos = Some(chaos);
            // Activate zero-float per-link background WAN packet/connection loss during live chaos
            // whenever `FaultCategory::NetworkFrame` (index 3) is enabled by Groce weights.
            if swarm_config.base_drop_rate_ppm > 0 && swarm_config.fault_category_weights[3] > 0 {
                self.runtime
                    .set_base_drop_rate_ppm(seed, swarm_config.base_drop_rate_ppm);
            }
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
                let mut min_overlap: usize = std::env::var("FIBER_DST_MIN_FAULT_OVERLAP")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(3);
                let mut min_categories: usize = std::env::var("FIBER_DST_MIN_FAULT_CATEGORIES")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(4);
                // Small 2-3 node topologies (`Line(2..3)`, `RandomConnected(3)`) have fewer
                // independent links/nodes to stack simultaneous orthogonal faults.
                if topology.nodes <= 3 {
                    min_overlap = min_overlap.min(2);
                    min_categories = min_categories.min(3);
                }
                // Skewed stress profiles (e.g. `RelayCrashStorm`) concentrate draws on a subset
                // of categories under Groce weights; when overlap concurrency is already high on
                // shorter waves, 3 distinct categories satisfies diversity without false positives.
                if !swarm_config.full_coverage_mode
                    && FaultProfile::from_seed(seed) != FaultProfile::Balanced
                    && payments <= 16
                    && overlaps >= 4
                {
                    min_categories = min_categories.min(3);
                }
                // Respect Groce-disabled fault categories so valid 5-category subsets on 2-node
                // topologies (where Crash cannot fire) do not falsely fail the diversity gate.
                let fireable_cats = swarm_config
                    .fault_category_weights
                    .iter()
                    .enumerate()
                    .filter(|&(idx, &w)| w > 0 && !(idx == 0 && topology.nodes < 3))
                    .count();
                min_categories = min_categories.min(fireable_cats);
                ensure!(
                    overlaps >= min_overlap,
                    "chaos concurrency gate failed: max_concurrent_faults={overlaps} < {min_overlap} (distinct_fault_categories={distinct_fault_categories}, peak_inflight={peak})"
                );
                ensure!(
                    distinct_fault_categories >= min_categories,
                    "chaos diversity gate failed: distinct_fault_categories={distinct_fault_categories} < {min_categories} (max_concurrent_faults={overlaps}, peak_inflight={peak})"
                );
            }
            // Run the live tick-driven reactive WorkloadEngine phase WITH active `Chaos`,
            // active `NodeSimClock` profiles, and active WAN `base_drop_rate_ppm` before healing.
            if !crate::shrink::is_filtered() {
                let reactive_count = self.run_reactive_workload_phase(
                    seed,
                    topology,
                    swarm_config,
                    &mut edges,
                    &mut invoices,
                    &mut ledger,
                )?;
                reconciled += reactive_count;
                planned_orders += reactive_count;
            }
            if self.runtime.total_base_drop_hits() > 0 {
                self.coverage.hit("swarm_wan_base_drop_hit");
            }
            self.runtime.set_base_drop_rate_ppm(seed, 0);
            self.chaos.take();
            self.clear_node_clock_skews();
            // Advance virtual Unix clock past `DEFAULT_GOSSIP_BAN_DURATION_MS` (10 min) so
            // any peer bans triggered by opposing in-wave clock skews expire cleanly before
            // post-chaos healthy recovery and UDT probes.
            self.advance_clock_by(11 * 60 * 1000);
            // Reset any link left half-open by a tail long-delay / clog / corrupt-wire frame at
            // the end of chaos and wait for all topology links to re-establish bidirectionally.
            for &(u, v) in links {
                if !self.runtime.link(u, v) {
                    self.runtime.reset_link(u, v);
                }
            }
            self.until("topology links reconnected after chaos", |s| {
                Ok(links
                    .iter()
                    .all(|&(u, v)| s.runtime.link(u, v))
                    .then_some(()))
            })?;
            self.runtime.sync_gossip()?;
            self.runtime.note("chaos recovery probes start");
        } else {
            let mut delay_rng = long_delay_rng(seed);
            let mut amountless_rng = root_prng.fork("random_amountless_wave");
            let delay_phase = delay_rng.as_mut().map(|rng| rng.random_range(0..phases));
            for phase in 0..phases {
                let count = payments / phases + usize::from(phase < payments % phases);
                let orders = (0..count).map(|index| {
                    let mut payment = sample_order(
                        index,
                        &mut workload,
                        &direct,
                        &multihop,
                        &deep_multihop,
                        &swarm_config.payment_kind_weights,
                    );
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

        // Advance past PaymentHistory's 60s failure-relaxation cooldown and any
        // `ChannelUpdateLimiter` window before restoring mutated `tlc_expiry_delta` values.
        self.advance_clock_by(61_000);

        // Restore any ready channel (including dynamically opened channels and nodes that were
        // offline during `InWaveUpdateState::cleanup()`) whose `tlc_expiry_delta` was lowered
        // below the heterogeneous `commitment_delay_epoch` ceiling during a chaos wave, then
        // sync gossip so all peers' `NetworkGraph`s observe the restored delta before healthy
        // recovery probes run.
        let restore_delta = fnn::fiber::config::DEFAULT_TLC_EXPIRY_DELTA - 60_000;
        let mut restored_any_delta = false;
        let node_count = self.runtime.peers.len();
        for node in 0..node_count {
            let Ok(store) = self.runtime.store(node) else {
                continue;
            };
            let channel_ids: Vec<Hash256> =
                fnn::fiber::channel::ChannelActorStateStore::get_channel_states(&store, None)
                    .into_iter()
                    .filter(|(_, _, st)| matches!(st, fnn::fiber_types::ChannelState::ChannelReady))
                    .map(|(_, id, _)| id)
                    .collect();
            for channel_id in channel_ids {
                if let Some(ch) = self.runtime.channel(node, &channel_id) {
                    if ch.is_ready() && ch.local_tlc_info.tlc_expiry_delta < restore_delta {
                        if let Ok(reply) = self.runtime.request(node, |reply| {
                            fnn::fiber::FiberActorCommand::ControlFiberChannel(
                                fnn::fiber::channel::ChannelCommandWithId {
                                    channel_id,
                                    command: fnn::fiber::channel::ChannelCommand::Update(
                                        fnn::fiber::channel::UpdateCommand {
                                            enabled: Some(true),
                                            tlc_expiry_delta: Some(restore_delta),
                                            tlc_minimum_value: None,
                                            tlc_fee_proportional_millionths: None,
                                        },
                                        reply,
                                    ),
                                },
                            )
                        }) {
                            let _ = self.reply("recovery restore tlc_expiry_delta", reply);
                            restored_any_delta = true;
                        }
                    }
                }
            }
        }
        if restored_any_delta {
            for _ in 0..20 {
                self.step()?;
            }
        }

        // Sync missed historical gossip announcements to nodes that crashed during funding
        // and propagate restored channel deltas before healthy recovery probes.
        self.runtime.sync_gossip()?;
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
            if let Some([u0, u1, u2]) = topology.find_two_hop_triple() {
                // Exercise UDT multi-hop channels, relay crash recovery, hold-invoice cancel, and 2
                // close variants on a verified 2-hop chain `[u0, u1, u2]`.
                let _udt = self.run_udt_multihop_workload(seed, [u0, u1, u2], true)?;
                if SimPrng::from_seed(seed).fork("udt_fc_sel").below_u64(4) == 2 {
                    udt_deferred_breach_pair = Some((u0, u1));
                }
            }
        }
        if continuous {
            let mut post_rng = SimPrng::from_seed(seed).fork("post_wave_probes");
            let mut excluded = vec![edge.channel];
            // Run non-destructive live-mesh probes BEFORE destructive close/reorg probes so
            // self_payment, 2-hop trampoline, keysend, and invoiceless preimage probes observe
            // intact multi-hop mesh liquidity.
            if topology.has_diamond_core() {
                self.run_swarm_m3_variant_diversification(&edges, topology.core, seed, lsp)?;
            }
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
            if topology.has_diamond_core() {
                self.run_random_double_adjacent_force_close(
                    &edges,
                    topology.core,
                    &excluded,
                    &mut post_rng,
                )?;
            }
            self.run_random_watchtower_early_sweep_and_combined_terminal(
                &edges,
                &excluded,
                &mut post_rng,
            )?;
            if topology.has_diamond_core() {
                self.run_random_staggered_mpp_deadline_probe(topology.core, &mut post_rng)?;
                let mut ch_hold_rng = SimPrng::from_seed(seed).fork("ch_hold_probes");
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
                self.run_random_bugs40_44_50_probes(topology.core)?;
            }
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
                    root_prng.fork("udt_deferred_breach").next_u64(),
                    udt_breach_pair.0,
                    udt_breach_pair.1,
                )?;
            }
            self.run_storage_corruption_fail_closed_probe(seed)?;
            self.run_partial_core_liveness_phase(seed, topology, &edges)?;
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

    /// Exercise `SilentBitrot`, `PhantomWrite`, and `MisdirectPage` against a real migrated
    /// Fiber SQLite store backed by `SimulatedDisk`, asserting deterministic fail-closed /
    /// integrity detection (on separate fresh connections so page cache never masks bitrot),
    /// real lost-write verification, and clean `DiskSnapshot` restoration. Runs inside
    /// `allow_faults_for_standalone_disk` so the live `Harness`'s `DriverFaultGuard` never
    /// suppresses faults on this isolated scratch disk.
    fn run_storage_corruption_fail_closed_probe(&mut self, seed: u64) -> Result<()> {
        use crate::sqlite_vfs::{allow_faults_for_standalone_disk, DiskFault, SimulatedDisk};
        use fiber_store::migration::{LATEST_DB_VERSION, MIGRATION_VERSION_KEY};
        use fiber_store::StorageBackend as _;
        use fnn::store::open_store_with_migration;

        let dir = self
            .runtime
            .storage_root
            .join(format!("storage-corrupt-probe-{seed}"));
        allow_faults_for_standalone_disk(|| {
            let disk = SimulatedDisk::new_in_memory(&dir)
                .map_err(|e| anyhow::anyhow!("storage corruption probe disk: {e}"))?;
            let mut prng = SimPrng::from_seed(seed).fork("storage_corrupt_probe");
            let sentinel_val: [u8; 64] = prng.random_array();
            {
                let store =
                    open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                        .map_err(|e| anyhow::anyhow!("storage corruption probe open: {e}"))?;
                store.put(MIGRATION_VERSION_KEY, LATEST_DB_VERSION.as_bytes());
                for i in 0..16u8 {
                    store.put([0xFA, i], sentinel_val);
                }
            }
            let clean_snap = disk
                .snapshot_disk()
                .map_err(|e| anyhow::anyhow!("storage corruption probe snapshot: {e}"))?;
            ensure!(
                clean_snap.file_count() >= 1,
                "storage corruption probe snapshot captured 0 files"
            );
            let db_path = dir.join("data.sqlite");

            // 1. SilentBitrot: deterministic persistent 1-bit flip on xRead verified across TWO
            //    separate fresh connections (bypassing SQLite page cache), asserting fail-closed
            //    corruption detection (never silently passing as `ok`).
            disk.arm(DiskFault::SilentBitrot);
            let check_fresh = || -> std::result::Result<String, String> {
                let conn = crate::sqlite_vfs::open_readonly_connection(&db_path)
                    .map_err(|e| e.to_string())?;
                conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .map_err(|e| e.to_string())
            };
            let r1 = check_fresh();
            let r2 = check_fresh();
            ensure!(
                disk.hit() == Some(DiskFault::SilentBitrot),
                "SilentBitrot did not fire on real SQLite read"
            );
            ensure!(
                r1 == r2,
                "SilentBitrot was not persistent across separate fresh connections: r1={r1:?} r2={r2:?}"
            );
            let detected = match &r1 {
                Err(msg) => {
                    msg.contains("malformed")
                        || msg.contains("not a database")
                        || msg.contains("corrupt")
                }
                Ok(status) => status != "ok",
            };
            ensure!(
                detected,
                "SilentBitrot failed to trigger fail-closed SQLITE_CORRUPT or integrity_check failure: {r1:?}"
            );
            disk.clear();
            disk.restore_disk_snapshot(&clean_snap)
                .map_err(|e| anyhow::anyhow!("restore after SilentBitrot: {e}"))?;

            // 2. PhantomWrite: silently drops xWrite while returning SQLITE_OK; cut power before
            //    dropping `store` so `sqlite3_close` cannot checkpoint RAM back onto disk, then
            //    reopen fresh store and prove the phantom key is genuinely absent while durable
            //    sentinel survives.
            {
                let store =
                    open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                        .map_err(|e| anyhow::anyhow!("reopen for PhantomWrite: {e}"))?;
                disk.arm(DiskFault::PhantomWrite);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    store.put([0xFB, 0x01], [0x55; 128]);
                }));
                ensure!(
                    disk.hit() == Some(DiskFault::PhantomWrite),
                    "PhantomWrite did not fire on real SQLite write"
                );
                disk.begin_power_loss()
                    .map_err(|e| anyhow::anyhow!("begin_power_loss after PhantomWrite: {e}"))?;
            }
            disk.complete_power_loss()
                .map_err(|e| anyhow::anyhow!("power loss after PhantomWrite: {e}"))?;
            disk.clear();
            {
                let after_phantom =
                    open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}));
                if let Ok(reopened) = after_phantom {
                    ensure!(
                        reopened.get([0xFB, 0x01]).is_none(),
                        "PhantomWrite key unexpectedly persisted after dropped xWrite"
                    );
                    ensure!(
                        reopened.get([0xFA, 7]).as_deref() == Some(sentinel_val.as_slice()),
                        "PhantomWrite corrupted pre-existing synced sentinel key"
                    );
                }
            }
            disk.restore_disk_snapshot(&clean_snap)
                .map_err(|e| anyhow::anyhow!("restore after PhantomWrite: {e}"))?;

            // 3. MisdirectPage: writes page payload to adjacent 4KiB offset; cut power before
            //    dropping `store` so `sqlite3_close` cannot repair the WAL from RAM cache, then
            //    reopen fresh store and assert SQLite either fails closed (`SQLITE_CORRUPT`) OR
            //    cleanly truncates the misdirected WAL frame so the misdirected key never silently
            //    commits corrupted.
            {
                let store =
                    open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                        .map_err(|e| anyhow::anyhow!("reopen for MisdirectPage: {e}"))?;
                disk.arm(DiskFault::MisdirectPage);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    store.put([0xFC, 0x01], [0xAA; 512]);
                }));
                ensure!(
                    disk.hit() == Some(DiskFault::MisdirectPage),
                    "MisdirectPage did not fire on real SQLite write"
                );
                disk.begin_power_loss()
                    .map_err(|e| anyhow::anyhow!("begin_power_loss after MisdirectPage: {e}"))?;
            }
            disk.complete_power_loss()
                .map_err(|e| anyhow::anyhow!("power loss after MisdirectPage: {e}"))?;
            disk.clear();
            {
                match open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                {
                    Err(_) => {} // Fail-closed on corrupt DB/WAL: valid!
                    Ok(reopened) => {
                        let key_absent = reopened.get([0xFC, 0x01]).is_none();
                        let integrity = crate::sqlite_vfs::open_readonly_connection(&db_path)
                            .and_then(|c| {
                                c.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                            });
                        let corrupt_detected = match integrity {
                            Err(_) => true,
                            Ok(ref s) => s != "ok",
                        };
                        ensure!(
                            key_absent || corrupt_detected,
                            "MisdirectPage neither failed closed nor truncated misdirected write"
                        );
                    }
                }
            }
            disk.restore_disk_snapshot(&clean_snap)
                .map_err(|e| anyhow::anyhow!("restore after MisdirectPage: {e}"))?;

            let verified =
                open_store_with_migration(&dir, true, 0, Box::new(|_| true), Box::new(|_| {}))
                    .map_err(|e| anyhow::anyhow!("verify restored store: {e}"))?;
            ensure!(
                verified.get([0xFA, 7]).as_deref() == Some(sentinel_val.as_slice()),
                "DiskSnapshot restoration lost committed sentinel key"
            );
            Ok(())
        })?;
        self.coverage.hit("swarm_storage_corruption_fail_closed");
        Ok(())
    }

    /// `Safety -> Partial-Core Liveness` phase: select a connected core subgraph `CoreMask` and
    /// keep one non-core node permanently crashed OR permanently partitioned while verifying that
    /// (1) core-to-core payments still succeed inside `CoreMask`, (2) a core channel touching the
    /// dead/partitioned non-core peer force-closes and settles on-chain without blocking, and
    /// (3) `PartialCoreLivenessOracle` distinguishes expected non-core pending reasons from fatal
    /// core blockers.
    fn run_partial_core_liveness_phase(
        &mut self,
        seed: u64,
        topology: &Topology,
        _edges: &[Edge],
    ) -> Result<()> {
        use crate::oracle::{CoreMask, PartialCoreLivenessOracle};
        use crate::scenario::faults::Fault;
        use fnn::invoice::InvoiceStore as _;

        if topology.nodes < 4 || self.runtime.watchtowers.is_none() {
            return Ok(());
        }
        let mut prng = SimPrng::from_seed(seed).fork("partial_core_liveness");
        // Find a non-LSP victim node whose removal keeps the remaining `core_nodes` connected.
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        for victim in 0..topology.nodes {
            if self.runtime.lsp_node == Some(victim) || !self.runtime.node_available(victim) {
                continue;
            }
            let remaining: BTreeSet<usize> = (0..topology.nodes)
                .filter(|&n| n != victim && self.runtime.node_available(n))
                .collect();
            if remaining.len() < 3 {
                continue;
            }
            let start = *remaining.iter().next().expect("non-empty core");
            let mut visited = BTreeSet::new();
            let mut queue = std::collections::VecDeque::new();
            visited.insert(start);
            queue.push_back(start);
            while let Some(cur) = queue.pop_front() {
                for &(u, v) in &topology.links {
                    let next = if u == cur {
                        v
                    } else if v == cur {
                        u
                    } else {
                        continue;
                    };
                    if remaining.contains(&next) && !visited.contains(&next) {
                        visited.insert(next);
                        queue.push_back(next);
                    }
                }
            }
            if visited.len() != remaining.len() {
                continue;
            }
            if let Some(core_peer) = topology.links.iter().find_map(|&(u, v)| {
                if u == victim && remaining.contains(&v) && self.runtime.link(v, victim) {
                    Some(v)
                } else if v == victim && remaining.contains(&u) && self.runtime.link(u, victim) {
                    Some(u)
                } else {
                    None
                }
            }) {
                candidates.push((victim, core_peer));
            }
        }
        let Some(&(victim, core_peer)) = candidates.get(if candidates.is_empty() {
            0
        } else {
            prng.random_range(0..candidates.len())
        }) else {
            return Ok(());
        };
        let core_nodes: BTreeSet<usize> = (0..topology.nodes)
            .filter(|&n| n != victim && self.runtime.node_available(n))
            .collect();
        // Pick a connected core-to-core edge for the liveness payment inside `CoreMask`.
        let Some((pay_from, pay_to)) = topology.links.iter().copied().find(|&(u, v)| {
            core_nodes.contains(&u) && core_nodes.contains(&v) && self.runtime.link(u, v)
        }) else {
            return Ok(());
        };

        // Ensure watchtowers are running BEFORE opening `victim_edge` so External watchtowers
        // receive `CreateChannel` upon funding confirmation.
        self.start_watchtowers([core_peer, victim])?;
        // Open a fresh channel `(core_peer, victim)` and a fresh core channel `(pay_from, pay_to)`
        // before permanently killing or partitioning `victim`.
        let victim_edge = self.public_edge(core_peer, victim, FUNDING_AMOUNT / 2, 0)?;
        let victim_ch = victim_edge.channel;
        let victim_funding_tx = victim_edge.funding_tx;
        let core_edge = self.public_edge(pay_from, pay_to, FUNDING_AMOUNT / 2, 0)?;
        let core_ch = core_edge.channel;
        let core_funding_op = self
            .runtime
            .channel(pay_from, &core_ch)
            .and_then(|st| st.get_funding_transaction_outpoint())
            .context("partial-core liveness missing core funding outpoint")?;
        self.drain_external_watchtowers()?;

        // Keep `victim` permanently dead (50%) or permanently partitioned (50%) throughout the
        // partial-core liveness verification phase.
        let keep_dead = prng.random_ratio(1, 2);
        let mut mask = CoreMask {
            core_nodes: core_nodes.clone(),
            dead_non_core: BTreeSet::new(),
            partitioned_non_core: BTreeSet::new(),
        };
        let mut victim_partitions = Vec::new();
        let victim_crash = if keep_dead {
            mask.dead_non_core.insert(victim);
            Some(Fault::Crash(victim).inject(&mut self.runtime)?)
        } else {
            mask.partitioned_non_core.insert(victim);
            for &(u, v) in &topology.links {
                if u == victim || v == victim {
                    let peer = if u == victim { v } else { u };
                    victim_partitions.push(
                        Fault::Partition {
                            from: victim,
                            to: peer,
                            one_way: false,
                        }
                        .inject(&mut self.runtime)?,
                    );
                }
            }
            None
        };
        for _ in 0..4 {
            self.step()?;
        }

        // 1. Force-close `(core_peer, victim)` from `core_peer` while `victim` remains permanently
        //    offline/partitioned and verify `core_peer` settles on-chain cleanly.
        let mut fc_reply = self.runtime.request(core_peer, |reply| {
            FiberActorCommand::ControlFiberChannel(fnn::fiber::channel::ChannelCommandWithId {
                channel_id: victim_ch,
                command: fnn::fiber::channel::ChannelCommand::Shutdown(
                    fnn::fiber::channel::ShutdownCommand {
                        close_script: None,
                        fee_rate: None,
                        force: true,
                    },
                    reply,
                ),
            })
        })?;
        self.until("partial-core force-close accepted", |_| {
            crate::scenario::receive(&mut fc_reply)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("partial-core force-close: {e}"))
        })?;
        let commitment = self.until("partial-core commitment confirmed on-chain", |s| {
            Ok(s.runtime.chain.funding_spend(victim_funding_tx))
        })?;
        // Advance past `commitment_delay_epoch` so CKB `since` maturity allows `core_peer`'s
        // watchtower to settle the commitment while `victim` stays permanently down/partitioned.
        self.advance_clock_by(10_000);
        // Drive ONLY `core_peer`'s watchtower + chain scan while `victim` stays permanently
        // dead or partitioned.
        self.scan_onchain([core_peer])?;
        self.until(
            "partial-core force-close settles on core_peer while victim stays down",
            |s| {
                if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                    s.scan_onchain([core_peer])?;
                }
                let core_spent = s.runtime.chain.commitment_spend(commitment).is_some();
                let core_closed = s
                    .runtime
                    .channel(core_peer, &victim_ch)
                    .is_some_and(|st| matches!(st.state, fnn::fiber::ChannelState::Closed(_)));
                Ok((core_spent && core_closed).then_some(()))
            },
        )?;

        // 2. Execute a live payment inside `CoreMask` (`pay_from -> pay_to`) while `victim` is
        //    still permanently dead/partitioned.
        let core_preimage = Hash256::from(prng.random_array::<32>());
        let core_pay_hash: Hash256 = fnn::fiber::HashAlgorithm::CkbHash
            .hash(core_preimage)
            .into();
        let core_amount = 100_000u128;
        let core_inv = self.create_public_hold_invoice(pay_to, core_amount, core_pay_hash)?;
        self.send_direct_routed_payment(
            pay_from,
            pay_to,
            core_funding_op,
            core_inv,
            core_amount,
            core_pay_hash,
        )?;
        self.until("partial-core payment Received on core payee", |s| {
            Ok((s.runtime.store(pay_to)?.get_invoice_status(&core_pay_hash)
                == Some(fnn::invoice::CkbInvoiceStatus::Received))
            .then_some(()))
        })?;
        let mut settle_rx = self.runtime.request(pay_to, |reply| {
            FiberActorCommand::SettleInvoice(core_pay_hash, core_preimage, reply)
        })?;
        self.until("partial-core payment settled", |_| {
            crate::scenario::receive(&mut settle_rx)?
                .transpose()
                .map_err(|e| anyhow::anyhow!("partial-core settle: {e:?}"))
        })?;
        self.until(
            "partial-core payment reaches Success and core_ch drains",
            |s| {
                let paid = s.runtime.payment_status(pay_from, core_pay_hash)
                    == Some(fnn::fiber::PaymentStatus::Success);
                let drained = [pay_from, pay_to].into_iter().all(|n| {
                    s.runtime.channel(n, &core_ch).is_some_and(|st| {
                        !st.tlc_state.waiting_ack && !st.any_tlc_pending() && !st.reestablishing
                    })
                });
                Ok((paid && drained).then_some(()))
            },
        )?;

        // 3. Assert `PartialCoreLivenessOracle` reports ZERO fatal core blockers while cleanly
        //    classifying any remaining channels touching `victim` as expected non-core pending.
        let non_core_pending = PartialCoreLivenessOracle::assert_core_liveness(
            &self.runtime,
            &mask,
            &[(pay_from, core_pay_hash)],
            &[(core_peer, victim_ch)],
        )?;
        self.runtime.note(format_args!(
            "partial-core liveness verified: core={} victim={} keep_dead={keep_dead} expected_non_core_pending={}",
            mask.core_nodes.len(),
            NAMES[victim],
            non_core_pending.len(),
        ));
        self.coverage.hit("swarm_partial_core_liveness_verified");

        // 4. Restore `victim` so global post-run full-mesh consistency & liveness oracles converge.
        if let Some(crash) = victim_crash {
            crash.heal(&mut self.runtime);
        }
        for part in victim_partitions {
            part.heal(&mut self.runtime);
        }
        self.until("partial-core victim restored online", |s| {
            Ok(
                (s.runtime.node_available(victim) && s.runtime.link(core_peer, victim))
                    .then_some(()),
            )
        })?;
        if keep_dead {
            self.start_watchtowers([victim, core_peer])?;
        }
        self.scan_onchain([core_peer, victim])?;
        self.until("partial-core victim observes settled force-close", |s| {
            if s.runtime.elapsed().as_millis().is_multiple_of(25) {
                s.scan_onchain([core_peer, victim])?;
            }
            let full_settled = s.runtime.chain.commitment_settled(commitment);
            let settled_close = [core_peer, victim].into_iter().all(|n| {
                s.runtime.channel(n, &victim_ch).is_some_and(|st| {
                    matches!(st.state, fnn::fiber::ChannelState::Closed(_))
                        && !st.is_waiting_onchain_settlement()
                })
            });
            let no_reestablishing = (0..topology.nodes).all(|n| {
                !s.runtime.node_available(n)
                    || s.runtime.store(n).is_ok_and(|store| {
                        use fnn::fiber::channel::ChannelActorStateStore as _;
                        !store.get_all_channel_states().into_iter().any(|st| {
                            !st.is_closed()
                                && st.reestablishing
                                && s.runtime
                                    .peers
                                    .iter()
                                    .position(|pk| *pk == st.remote_pubkey)
                                    .is_some_and(|peer| s.runtime.node_available(peer))
                        })
                    })
            });
            Ok((full_settled && settled_close && no_reestablishing).then_some(()))
        })?;
        Ok(())
    }

    fn random_fund(
        &mut self,
        orders: impl IntoIterator<Item = (usize, usize, u128)>,
        funding_txs: &mut BTreeSet<Hash256>,
        mut batch: Option<(usize, &mut SimPrng)>,
        channels_per_link: usize,
        swarm_config: Option<&SwarmConfig>,
        edge_offset: usize,
    ) -> Result<Vec<Edge>> {
        let mut edges = Vec::new();
        let mut saw_high_delay = false;
        let mut saw_default_or_low_delay = false;
        for (index, (from, to, amount)) in orders.into_iter().enumerate() {
            let delay_epoch = swarm_config
                .and_then(|cfg| cfg.channel_commitment_delay_epoch(edge_offset + index));
            if delay_epoch.is_some() {
                saw_high_delay = true;
            } else {
                saw_default_or_low_delay = true;
            }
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
                            commitment_delay_epoch: delay_epoch,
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
                            commitment_delay_epoch: delay_epoch,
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
                    .open_between_with_delay(
                        from,
                        to,
                        amount,
                        RELAY_FEE_PPM,
                        true,
                        fault,
                        delay_epoch,
                    )
                    .with_context(|| format!("opening {}-{}", NAMES[from], NAMES[to]))
                {
                    Ok(edge) => break edge,
                    Err(err)
                        if attempt < max_attempts
                            && err.chain().any(|c| {
                                let msg = c.to_string();
                                msg.contains("funding aborted on both endpoints")
                                    || msg.contains("timed out waiting for acceptance request")
                                    || msg.contains(
                                        "timed out waiting for quiet initial TCP connection",
                                    )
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
        if saw_high_delay && saw_default_or_low_delay {
            self.coverage.hit("heterogeneous_commitment_delay_opened");
        }
        self.step()?; // Deliver remaining channel advertisements before routing.
        Ok(edges)
    }

    fn random_startup(&mut self, links: &[(usize, usize)], setup: &mut SimPrng) -> Result<()> {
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

    /// Open-ended tick-driven reactive workload phase driven by [`WorkloadEngine`] **while
    /// `self.chaos`, continuous `NodeSimClock` profiles, and WAN `base_drop_rate_ppm` remain
    /// live**:
    /// observes live online nodes and real channel liquidity on every tick, switches between
    /// Markov `Idle` / `Burst` regimes, samples bimodal hot/cold `(payer, payee)` pairs using
    /// Groce `payment_kind_weights`, immediately prepares and dispatches `SendPayment` RPCs on
    /// that tick, and organically interleaves mid-wave fee updates (`RELAY_FEE_PPM` /
    /// `MUTATED_RELAY_FEE_PPM`), newly opened Ledger-registered hot channels, and LSP wallet link
    /// toggles.
    fn run_reactive_workload_phase(
        &mut self,
        seed: u64,
        topology: &Topology,
        swarm_config: &SwarmConfig,
        edges: &mut Vec<Edge>,
        invoices: &mut SimPrng,
        ledger: &mut Ledger,
    ) -> Result<usize> {
        let mut all_pairs = topology.pairs(true);
        all_pairs.extend(topology.pairs(false));
        if all_pairs.is_empty() {
            return Ok(0);
        }
        let budget = 16usize;
        let mut engine = WorkloadEngine::new(
            seed,
            all_pairs,
            swarm_config.payment_kind_weights,
            budget,
            4,
        );
        let wallet_count = self.runtime.wallets.borrow().len();
        let mut live_payments = Vec::with_capacity(budget);
        let mut fee_updates_applied = 0usize;
        let mut channels_opened = 0usize;
        let mut tenant_toggles = 0usize;

        // Re-arm Chaos for the live reactive window so faults overlap with tick-driven orders
        // and organic churn instead of running against a quiet healed mesh.
        if let Some(chaos) = self.chaos.as_mut() {
            let now = self.runtime.elapsed();
            let reactive_chaos_seed = SimPrng::from_seed(seed)
                .fork("reactive_chaos_wave")
                .next_u64();
            chaos.begin_payment_wave(reactive_chaos_seed, now + TICK * 4, now + TICK * 90, budget);
        }

        for tick in 0..80usize {
            let specs = engine.next_tick_orders(|from, to| {
                if !self.runtime.node_available(from) || !self.runtime.node_available(to) {
                    return None;
                }
                // Live outbound liquidity available on `from`'s online channels at this tick.
                let mut max_liq = 0u128;
                for e in edges.iter() {
                    if !self
                        .runtime
                        .channel_online(e.sender, e.receiver, &e.channel)
                    {
                        continue;
                    }
                    if e.sender == from || e.receiver == from {
                        if let Some(st) = self.runtime.channel(from, &e.channel) {
                            max_liq = max_liq.max(st.get_local_balance());
                        }
                    }
                }
                (max_liq > 0).then_some(max_liq)
            });

            // Immediately create invoices, register in Ledger, and submit `SendPayment` on THIS
            // tick while live chaos and earlier reactive payments are in flight.
            for spec in specs {
                if !self.runtime.node_available(spec.from) || !self.runtime.node_available(spec.to)
                {
                    continue;
                }
                let is_adj = topology
                    .links
                    .binary_search(&link(spec.from, spec.to))
                    .is_ok();
                let kind = match spec.kind_idx {
                    0 => Kind::Direct,
                    1 if !is_adj => Kind::Multihop,
                    2 if !is_adj && topology.has_diamond_core() => Kind::Mpp,
                    _ if is_adj => Kind::Direct,
                    _ => Kind::Multihop,
                };
                let mut ord = order(0, spec.from, spec.to, kind, spec.amount);
                match spec.amount_regime {
                    super::workload::AmountRegime::SubOccupiedCap => {
                        self.coverage.hit("multimodal_sub_occupied_amount");
                    }
                    super::workload::AmountRegime::AtOccupiedCap => {
                        self.coverage.hit("multimodal_boundary_occupied_amount");
                    }
                    super::workload::AmountRegime::AboveOccupiedCap => {
                        self.coverage.hit("multimodal_above_occupied_amount");
                    }
                    _ => {}
                }
                if spec.kind_idx == 3 {
                    ord.hold = Some(HoldPlan {
                        action: HoldAction::Settle,
                        delay_ticks: 0,
                        release_after_tick: Some(2),
                    });
                } else if spec.kind_idx == 4 {
                    ord.amountless = true;
                }
                let Ok(mut payment) = self.prepare_payment_unchecked(ord, invoices, ledger) else {
                    continue;
                };
                let max_parts = if payment.order.kind == Kind::Mpp {
                    2 + u64::from(payment.hash.as_ref()[0] % 3)
                } else {
                    1
                };
                if let Ok(reply) = self.runtime.request(payment.order.from, |reply| {
                    FiberActorCommand::SendPayment(
                        fnn::fiber::payment::SendPaymentCommand {
                            invoice: Some(payment.invoice.clone()),
                            amount: payment.order.amountless.then_some(payment.order.amount),
                            max_parts: Some(max_parts),
                            max_fee_rate: Some(5),
                            ..Default::default()
                        },
                        reply,
                    )
                }) {
                    payment.admission = super::Admission::Submitted(reply);
                }
                live_payments.push(payment);
            }

            if let Some(churn) = engine.maybe_propose_churn(tick, edges.len(), wallet_count, 3) {
                match churn {
                    ReactiveChurnAction::UpdateChannelFee {
                        edge_idx,
                        new_fee_ppm,
                    } => {
                        if let Some(edge) = edges.get(edge_idx) {
                            if self.runtime.channel_online(
                                edge.sender,
                                edge.receiver,
                                &edge.channel,
                            ) {
                                // Map baseline `RELAY_FEE_PPM` back to `edge.fee` (which may be
                                // `1_050` on the pre-mutated core edge) so `Ledger::check_attempt`
                                // always observes either `edge.fee` or `MUTATED_RELAY_FEE_PPM`.
                                let applied_fee = if new_fee_ppm == RELAY_FEE_PPM {
                                    edge.fee
                                } else {
                                    new_fee_ppm
                                };
                                if let Ok(mut reply) = self.runtime.request(edge.sender, |reply| {
                                    FiberActorCommand::ControlFiberChannel(
                                        fnn::fiber::channel::ChannelCommandWithId {
                                            channel_id: edge.channel,
                                            command: fnn::fiber::channel::ChannelCommand::Update(
                                                fnn::fiber::channel::UpdateCommand {
                                                    enabled: None,
                                                    tlc_expiry_delta: None,
                                                    tlc_minimum_value: None,
                                                    tlc_fee_proportional_millionths: Some(
                                                        applied_fee,
                                                    ),
                                                },
                                                reply,
                                            ),
                                        },
                                    )
                                }) {
                                    // Step a few ticks to observe the RPC completion under live chaos.
                                    for _ in 0..8 {
                                        if let Ok(Ok(())) = reply.try_recv() {
                                            fee_updates_applied += 1;
                                            break;
                                        }
                                        self.step()?;
                                        ledger.observe(self)?;
                                    }
                                }
                            }
                        }
                    }
                    ReactiveChurnAction::OpenHotChannel { from, to } => {
                        if channels_opened == 0
                            && topology.links.binary_search(&link(from, to)).is_ok()
                            && self.runtime.link(from, to)
                            && self.runtime.node_available(from)
                            && self.runtime.node_available(to)
                            && self.chaos.as_ref().is_none_or(|c| {
                                !c.has_active_node_fault_in(
                                    from,
                                    &[
                                        crate::scenario::faults::FaultCategory::Crash,
                                        crate::scenario::faults::FaultCategory::Storage,
                                    ],
                                ) && !c.has_active_node_fault_in(
                                    to,
                                    &[
                                        crate::scenario::faults::FaultCategory::Crash,
                                        crate::scenario::faults::FaultCategory::Storage,
                                    ],
                                )
                            })
                        {
                            // Open a live hot-link channel and register it in BOTH `edges` and
                            // `ledger` so every TLC routed through it is 100% balance-audited.
                            if let Ok(new_edge) = self.open_between(
                                from,
                                to,
                                FUNDING_AMOUNT / 4,
                                RELAY_FEE_PPM,
                                false,
                                OpeningFault::None,
                            ) {
                                ledger.add_edge(new_edge.clone());
                                edges.push(new_edge);
                                channels_opened += 1;
                            }
                        }
                    }
                    ReactiveChurnAction::ToggleTenantLink { wallet } => {
                        if wallet < wallet_count {
                            let _ = self.runtime.partition_wallet(wallet, true);
                            self.step()?;
                            ledger.observe(self)?;
                            let _ = self.runtime.partition_wallet(wallet, false);
                            tenant_toggles += 1;
                        }
                    }
                }
            }
            // Step live simulation + audit TLC settlements on every tick while payments are in flight.
            self.step()?;
            ledger.observe(self)?;
            if engine.is_exhausted() {
                break;
            }
        }

        let count = live_payments.len();
        if !live_payments.is_empty() {
            let _ =
                self.drive_payment_wave("reactive workload", &mut live_payments, &mut [], ledger)?;
            ledger.check_payments(self, &live_payments, false)?;
            self.coverage.hit("swarm_reactive_workload_engine");
        } else if let Some(chaos) = self.chaos.as_mut() {
            // Heal any active reactive-phase faults cleanly when zero payments were dispatched
            // so crashed nodes, partitions, or disk faults never leak into downstream probes.
            chaos.stop_at(self.runtime.elapsed());
            chaos.release_cuts(&mut self.runtime);
            self.until("reactive chaos healed with empty batch", |s| {
                let now = s.runtime.elapsed();
                Ok((s.chaos.as_ref().is_some_and(|c| c.quiescent(now))
                    && (0..s.runtime.peers.len()).all(|node| s.runtime.node_available(node)))
                .then_some(()))
            })?;
        }
        if fee_updates_applied + channels_opened + tenant_toggles > 0 {
            self.coverage.hit("swarm_reactive_churn");
        }
        self.runtime.note(format_args!(
            "reactive workload finished emitted={} dispatched={count} regime_transitions={} fee_updates={} opened={} tenant_toggles={}",
            engine.emitted_payments(),
            engine.regime_transitions(),
            fee_updates_applied,
            channels_opened,
            tenant_toggles
        ));
        Ok(count)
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
    rng: &mut SimPrng,
    direct: &[(usize, usize)],
    multihop: &[(usize, usize)],
    deep_multihop: &[(usize, usize)],
    payment_kind_weights: &[u64; 5],
) -> Order {
    let kind = if multihop.is_empty() {
        Kind::Direct
    } else {
        // Honor Groce `payment_kind_weights[0..3]` (`Direct`, `Multihop`, `Mpp`), falling back to
        // equal weights if all 3 happen to be zero.
        let w = [
            payment_kind_weights[0].max(1),
            payment_kind_weights[1],
            payment_kind_weights[2],
        ];
        match rng.choose_weighted(&w) {
            0 => Kind::Direct,
            1 => Kind::Multihop,
            _ => Kind::Mpp,
        }
    };
    let pairs = match kind {
        Kind::Direct => direct,
        Kind::Multihop if !deep_multihop.is_empty() && rng.random_ratio(1, 4) => deep_multihop,
        Kind::Multihop | Kind::Mpp if !multihop.is_empty() => multihop,
        _ => direct,
    };
    let &(from, to) = pairs.choose(rng).expect("non-empty pair class");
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
