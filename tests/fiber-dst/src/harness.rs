use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use anyhow::{anyhow, ensure, Context, Result};
use ckb_types::prelude::*;
use fnn::fiber::channel::{ChannelActorState, ChannelActorStateStore};
use fnn::fiber::gossip::GossipMessageUpdates;
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::PaymentSessionExt;
use fnn::fiber::types::BroadcastMessageWithTimestamp;
use fnn::fiber::{
    ChannelConnectivityState, ChannelState, FiberActorCommand, Hash256, NetworkActorMessage,
    PaymentStatus, Privkey, Pubkey, PublicNetworkEvent,
};
use fnn::lsp::{LspPaymentDeliveryStore, LspServiceMessage, TenantRegistryStore};
use fnn::simulation;
use fnn::store::NodeNamespace;

use crate::chain::SimulatedChain;
use crate::chain_fault::{ChainFaultHit, SimulatedChainAccess};
use crate::sqlite_vfs::SimulatedDisk;
use fnn::store::{open_store_with_migration, Store};
use ractor::{ActorRef, RpcReplyPort};
use rand::{rngs::StdRng, Rng, SeedableRng};
use tokio::sync::oneshot;

use crate::host::{send, Host, LinkControl, Nodes, Peer, Slot, Trace, NAMES};
use crate::lsp::{
    LspHostConfig, LspSlot, WalletCommand, WalletHost, WalletSlot, Wallets, WALLET_HOSTS,
};
use crate::tower::{Tower, TowerMode};

pub(crate) const EPOCH: Duration = Duration::from_secs(1_700_000_000);
pub(crate) const TICK: Duration = Duration::from_millis(5);

pub(crate) struct Harness {
    world: turmoil::Sim<'static>,
    pub(crate) nodes: Nodes,
    pub(crate) peers: Vec<Pubkey>,
    pub(crate) trace: Trace,
    pub(crate) storage_root: PathBuf,
    snapshots: RefCell<BTreeMap<(usize, Hash256), ChannelSnapshot>>,
    pub(crate) recorded_hold_deadlines: RefCell<BTreeMap<(usize, Hash256, Hash256, u64), u64>>,
    pub(crate) links: BTreeMap<(usize, usize), LinkControl>,
    pub(crate) chain: SimulatedChain,
    pub(crate) chain_access: Vec<SimulatedChainAccess>,
    pub(crate) chain_hits: Vec<Vec<ChainFaultHit>>,
    pub(crate) disks: Vec<SimulatedDisk>,
    _driver_fault_guard: crate::sqlite_vfs::DriverFaultGuard,
    pub(crate) watchtower_disks: Vec<SimulatedDisk>,
    pub(crate) watchtowers: Option<Vec<Tower>>,
    pub(crate) tower_hits: Vec<Vec<ChainFaultHit>>,
    pub(crate) lsp_node: Option<usize>,
    pub(crate) lsp_slot: LspSlot,
    pub(crate) wallets: Wallets,
    pub(crate) wallet_dirs: Vec<PathBuf>,
    pub(crate) secrets: Vec<(String, String)>,
    pub(crate) step_count: u64,
    gossip_history: Vec<(usize, BroadcastMessageWithTimestamp)>,
    gossip_cursors: Vec<GossipDeliveryCursor>,
    gossip_in_flight: Vec<Vec<usize>>,
    partitioned_links: BTreeSet<(usize, usize)>,
    gossip_catchup_pending: bool,
    // A fixture can take ownership of peer advertisement delivery.
    pub(crate) captured_gossip: Option<Vec<(usize, BroadcastMessageWithTimestamp)>>,
}

#[derive(Default)]
struct GossipDeliveryCursor {
    /// All `gossip_history` indices in `0..prefix` have been delivered to this node.
    prefix: usize,
    /// Indices `>= prefix` already delivered while earlier broadcasts from partitioned
    /// peers were still unseen.
    ahead: BTreeSet<usize>,
}

impl GossipDeliveryCursor {
    fn contains(&self, idx: usize) -> bool {
        idx < self.prefix || self.ahead.contains(&idx)
    }

    fn mark_delivered(&mut self, idx: usize) {
        if idx < self.prefix {
            return;
        }
        if idx == self.prefix {
            self.prefix += 1;
            while self.ahead.remove(&self.prefix) {
                self.prefix += 1;
            }
        } else {
            self.ahead.insert(idx);
        }
    }

    fn unmark_delivered(&mut self, idx: usize) {
        if idx < self.prefix {
            for keep in (idx + 1)..self.prefix {
                self.ahead.insert(keep);
            }
            self.prefix = idx;
        } else {
            self.ahead.remove(&idx);
        }
    }
}

struct ChannelSnapshot {
    records: simulation::ChannelRecords,
    state: Rc<ChannelActorState>,
}

pub(crate) struct LspSetup {
    pub(crate) lsp_node: usize,
    pub(crate) wallet_count: usize,
    pub(crate) tenant_liquidity: u128,
    pub(crate) config: fnn::lsp::LspConfig,
}

pub(crate) struct HarnessOptions {
    pub(crate) duration: Duration,
    pub(crate) tcp_capacity: Option<usize>,
    pub(crate) tower_mode: Option<TowerMode>,
    pub(crate) funding_timeout_seconds: Option<u64>,
    pub(crate) store_channel_cache_capacity: Option<usize>,
    pub(crate) lsp: Option<LspSetup>,
}

impl Harness {
    pub(crate) fn new(
        seed: u64,
        path: &std::path::Path,
        trace: Trace,
        edges: &[(usize, usize)],
        options: HarnessOptions,
    ) -> Result<Self> {
        Self::new_with_shared_watchtower(seed, path, trace, edges, options, None)
    }

    pub(crate) fn new_with_shared_watchtower(
        seed: u64,
        path: &std::path::Path,
        trace: Trace,
        edges: &[(usize, usize)],
        options: HarnessOptions,
        shared_watchtower: Option<usize>,
    ) -> Result<Self> {
        let _ = fnn::ckb::contracts::try_set_contracts_context(
            fnn::ckb::tests::test_utils::MOCK_CONTEXT
                .read()
                .expect("read mock contracts context")
                .contracts_context
                .clone(),
        );
        let HarnessOptions {
            duration,
            tcp_capacity,
            tower_mode,
            funding_timeout_seconds,
            store_channel_cache_capacity,
            lsp,
        } = options;
        let mut builder = turmoil::Builder::new();
        builder
            .rng_seed(seed)
            .epoch(UNIX_EPOCH + EPOCH)
            .tick_duration(TICK)
            .min_message_latency(Duration::from_millis(1))
            .max_message_latency(Duration::from_millis(4))
            .simulation_duration(duration);
        if let Some(capacity) = tcp_capacity {
            builder.tcp_capacity(capacity);
        }
        let mut world = builder.build();
        let count = edges
            .iter()
            .map(|(a, b)| (*a).max(*b))
            .max()
            .expect("graph edges")
            + 1;
        let nodes = Rc::new(RefCell::new((0..count).map(|_| Slot::default()).collect()));
        let chain = SimulatedChain::default();
        let mut identities = StdRng::seed_from_u64(seed ^ 0x6e6f_6465);
        let keys: Vec<_> = (1..=count)
            .map(|id| Privkey::from([id as u8; 32]))
            .collect();
        let peers: Vec<_> = keys.iter().map(Privkey::pubkey).collect();
        let links: BTreeMap<_, _> = edges
            .iter()
            .flat_map(|&(a, b)| [(a, b), (b, a)])
            .map(|edge| (edge, LinkControl::default()))
            .collect();
        let chain_access: Vec<_> = (0..count)
            .map(|_| SimulatedChainAccess::default())
            .collect();
        let watchtowers = tower_mode.map(|mode| {
            (0..count)
                .map(|node| {
                    let mut tower = Tower::new(node, mode, trace.clone());
                    if let Some(server) = shared_watchtower {
                        tower.use_external_server(server);
                    }
                    tower
                })
                .collect::<Vec<_>>()
        });
        let lsp_slot: LspSlot = Default::default();
        let lsp_node = lsp.as_ref().map(|setup| setup.lsp_node);
        let wallet_count = lsp.as_ref().map_or(0, |setup| setup.wallet_count);
        let wallets: Wallets = Rc::new(RefCell::new(
            (0..wallet_count).map(|_| WalletSlot::default()).collect(),
        ));
        let mut disks = Vec::with_capacity(count);
        let mut secrets: Vec<(String, String)> = Vec::new();
        let mut wallet_dirs: Vec<PathBuf> = Vec::new();
        for (index, key) in keys.into_iter().enumerate() {
            secrets.push((
                format!("node_{}_privkey", NAMES[index]),
                hex::encode([(index + 1) as u8; 32]),
            ));
            let path = path.join(NAMES[index]);
            let disk = SimulatedDisk::new(&path).map_err(|error| anyhow!(error))?;
            disks.push(disk.clone());
            let lsp_cfg = lsp
                .as_ref()
                .filter(|setup| setup.lsp_node == index)
                .map(|setup| {
                    let mut biscuit_seed = [0u8; 32];
                    for (i, byte) in biscuit_seed.iter_mut().enumerate() {
                        *byte = ((seed.wrapping_add(i as u64).wrapping_mul(31)) ^ 0x5a) as u8;
                    }
                    secrets.push((
                        format!("lsp_{}_biscuit_seed", NAMES[index]),
                        hex::encode(biscuit_seed),
                    ));
                    LspHostConfig {
                        dir: path.join("lsp"),
                        biscuit_seed,
                        config: setup.config.clone(),
                        tenant_liquidity: setup.tenant_liquidity,
                        slot: lsp_slot.clone(),
                    }
                });
            let host = Host {
                index,
                key,
                peers: links
                    .iter()
                    .filter(|((from, _), _)| *from == index)
                    .map(|(&(_, to), control)| Peer {
                        index: to,
                        key: peers[to],
                        control: control.clone(),
                    })
                    .collect(),
                entropy: identities.random(),
                path,
                chain: chain.clone(),
                access: chain_access[index].clone(),
                disk,
                nodes: nodes.clone(),
                trace: trace.clone(),
                watchtower: watchtowers.as_ref().map(|controls| controls[index].clone()),
                funding_timeout_seconds,
                store_channel_cache_capacity,
                lsp: lsp_cfg,
            };
            world.host(NAMES[index], move || {
                let host = host.clone();
                async move { Ok(host.run().await?) }
            });
        }
        if let Some(setup) = &lsp {
            for (wallet_index, &wallet_name) in
                WALLET_HOSTS.iter().enumerate().take(setup.wallet_count)
            {
                let mut root_key = [0u8; 32];
                root_key[0] = 0x70 + wallet_index as u8;
                root_key[1..9].copy_from_slice(&seed.to_le_bytes());
                let mut funding_bytes = [0u8; 32];
                funding_bytes[0] = 0x90 + wallet_index as u8;
                funding_bytes[1..9].copy_from_slice(&seed.to_le_bytes());
                secrets.push((format!("{wallet_name}_root_key"), hex::encode(root_key)));
                secrets.push((
                    format!("{wallet_name}_funding_key"),
                    hex::encode(funding_bytes),
                ));
                let wallet_dir = path.join(wallet_name);
                wallet_dirs.push(wallet_dir.clone());
                let wallet = WalletHost {
                    index: wallet_index,
                    root_key,
                    funding_key: Privkey::from(funding_bytes),
                    lsp_index: setup.lsp_node,
                    lsp_pubkey: peers[setup.lsp_node],
                    lsp_slot: lsp_slot.clone(),
                    path: wallet_dir,
                    chain: chain.clone(),
                    wallets: wallets.clone(),
                    trace: trace.clone(),
                };
                world.host(wallet_name, move || {
                    let wallet = wallet.clone();
                    async move { Ok(wallet.run().await?) }
                });
            }
        }
        let mut watchtower_disks = Vec::new();
        if let Some(towers) = watchtowers
            .as_ref()
            .filter(|_| tower_mode == Some(TowerMode::External))
        {
            for (node, tower) in towers.iter().enumerate() {
                if shared_watchtower.is_some_and(|server| server != node) {
                    continue;
                }
                let tower = tower.clone();
                let store_path = path.join(tower.name());
                let disk = SimulatedDisk::new(&store_path).map_err(|error| anyhow!(error))?;
                watchtower_disks.push(disk.clone());
                let chain = chain.clone();
                let key = if shared_watchtower == Some(node) {
                    Privkey::from([0x57; 32])
                } else {
                    Privkey::from([(node + 1) as u8; 32])
                };
                world.host(tower.name(), move || {
                    let tower = tower.clone();
                    let path = store_path.clone();
                    let chain = chain.clone();
                    let key = key.clone();
                    let disk = disk.clone();
                    async move { Ok(tower.run_external(path, chain, key, disk).await?) }
                });
            }
        }
        Ok(Self {
            world,
            nodes,
            peers,
            trace,
            storage_root: path.to_path_buf(),
            snapshots: RefCell::default(),
            recorded_hold_deadlines: RefCell::default(),
            links,
            chain,
            chain_access,
            chain_hits: vec![Vec::new(); count],
            disks,
            _driver_fault_guard: crate::sqlite_vfs::DriverFaultGuard::new(),
            watchtower_disks,
            watchtowers,
            tower_hits: vec![Vec::new(); count],
            lsp_node,
            lsp_slot,
            wallets,
            wallet_dirs,
            secrets,
            step_count: 0,
            gossip_history: Vec::new(),
            gossip_cursors: (0..count)
                .map(|_| GossipDeliveryCursor::default())
                .collect(),
            gossip_in_flight: vec![Vec::new(); count],
            partitioned_links: BTreeSet::new(),
            gossip_catchup_pending: false,
            captured_gossip: None,
        })
    }

    pub(crate) fn note(&self, event: impl std::fmt::Display) {
        let ms = self.world.elapsed().as_millis();
        self.trace
            .borrow_mut()
            .push(format!("driver +{ms:05}ms {event}"));
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.world.elapsed()
    }

    pub(crate) fn step(&mut self) -> Result<()> {
        self.step_count += 1;
        crate::sqlite_vfs::allow_faults_for_step(|| self.world.step())
            .map_err(|error| anyhow!(error.to_string()))?;
        for (node, (access, name)) in self.chain_access.iter().zip(NAMES).enumerate() {
            for hit in access.take_hits() {
                self.note(format_args!(
                    "{name} CKB {:?} {} {:?}",
                    hit.endpoint, hit.request, hit.fault
                ));
                self.chain_hits[node].push(hit);
            }
        }
        if let Some(towers) = &self.watchtowers {
            for (node, tower) in towers.iter().enumerate() {
                for hit in tower.access.take_hits() {
                    self.note(format_args!(
                        "{} CKB {:?} {} {:?}",
                        tower.name(),
                        hit.endpoint,
                        hit.request,
                        hit.fault
                    ));
                    self.tower_hits[node].push(hit);
                }
            }
        }
        // Deliver real signed advertisements as a stable batch to reachable online graphs.
        let new_start = self.gossip_history.len();
        {
            let mut nodes = self.nodes.borrow_mut();
            for (idx, slot) in nodes.iter().enumerate() {
                if slot.node.is_some() && !slot.storage_failed {
                    self.gossip_in_flight[idx].clear();
                }
            }
            if let Some(captured) = &mut self.captured_gossip {
                captured.extend(nodes.iter_mut().enumerate().flat_map(|(node, slot)| {
                    std::mem::take(&mut slot.broadcasts)
                        .into_iter()
                        .map(move |message| (node, message))
                }));
                return Ok(());
            }
            for (src, slot) in nodes.iter_mut().enumerate() {
                for message in std::mem::take(&mut slot.broadcasts) {
                    self.gossip_history.push((src, message));
                }
            }
        }
        if self.gossip_catchup_pending {
            self.gossip_catchup_pending = false;
            self.deliver_gossip_deltas(0)?;
        } else if self.gossip_history.len() > new_start {
            self.deliver_gossip_deltas(new_start)?;
        }
        Ok(())
    }

    fn reachable_online_mask(&self, nodes: &[Slot], origin: usize) -> u64 {
        let count = nodes.len();
        debug_assert!(count <= 64);
        if origin >= count || nodes[origin].node.is_none() || nodes[origin].storage_failed {
            return 0;
        }
        let mut visited = 1u64 << origin;
        let mut queue = VecDeque::with_capacity(count);
        queue.push_back(origin);
        while let Some(u) = queue.pop_front() {
            for (&(from, to), _) in self.links.range((u, 0)..(u + 1, 0)) {
                debug_assert_eq!(from, u);
                if to < count
                    && (visited & (1u64 << to)) == 0
                    && !self.partitioned_links.contains(&(from, to))
                    && nodes[to].node.is_some()
                    && !nodes[to].storage_failed
                {
                    visited |= 1u64 << to;
                    queue.push_back(to);
                }
            }
        }
        visited
    }

    /// Deliver unseen `gossip_history` deltas starting at `min_index` to each online node
    /// that is currently reachable in the unpartitioned peer graph from either the broadcast's
    /// origin or another online node that already holds that broadcast.
    fn deliver_gossip_deltas(&mut self, min_index: usize) -> Result<()> {
        let history_len = self.gossip_history.len();
        if history_len <= min_index {
            return Ok(());
        }
        let nodes_rc = self.nodes.clone();
        let nodes = nodes_rc.borrow();
        let count = nodes.len();
        let any_behind = (0..count).any(|dst| {
            nodes[dst].node.is_some()
                && !nodes[dst].storage_failed
                && self.gossip_cursors[dst].prefix < history_len
        });
        if !any_behind {
            return Ok(());
        }

        let reachable: Vec<u64> = (0..count)
            .map(|src| self.reachable_online_mask(&nodes, src))
            .collect();
        let mut can_reach_dst = vec![0u64; count];
        for (src, &mask) in reachable.iter().enumerate() {
            let mut m = mask;
            while m != 0 {
                let dst = m.trailing_zeros() as usize;
                can_reach_dst[dst] |= 1u64 << src;
                m &= m - 1;
            }
        }

        let mut newly_delivered: Vec<(usize, Vec<usize>)> = Vec::new();
        for dst in 0..count {
            let slot = &nodes[dst];
            if slot.storage_failed {
                continue;
            }
            let Some(node) = &slot.node else {
                continue;
            };
            let start = self.gossip_cursors[dst].prefix.max(min_index);
            if start >= history_len {
                continue;
            }
            let sources_mask = can_reach_dst[dst];
            let mut delta = Vec::new();
            let mut indices = Vec::new();
            for idx in start..history_len {
                if self.gossip_cursors[dst].contains(idx) {
                    continue;
                }
                let (origin, ref message) = self.gossip_history[idx];
                let origin_reaches = (sources_mask & (1u64 << origin)) != 0;
                let holder_reaches = if origin_reaches {
                    true
                } else {
                    let mut m = sources_mask;
                    let mut found = false;
                    while m != 0 {
                        let holder = m.trailing_zeros() as usize;
                        if self.gossip_cursors[holder].contains(idx) {
                            found = true;
                            break;
                        }
                        m &= m - 1;
                    }
                    found
                };
                if holder_reaches {
                    delta.push(message.clone());
                    indices.push(idx);
                }
            }
            if !delta.is_empty() {
                send(
                    &node.actor,
                    NetworkActorMessage::new_event(PublicNetworkEvent::GossipMessageUpdates(
                        GossipMessageUpdates::new(delta),
                    )),
                )?;
                newly_delivered.push((dst, indices));
            }
        }

        for (dst, indices) in newly_delivered {
            for idx in indices {
                self.gossip_cursors[dst].mark_delivered(idx);
                self.gossip_in_flight[dst].push(idx);
            }
        }
        Ok(())
    }

    /// Replay unseen recorded signed gossip announcements to reachable online nodes so nodes
    /// that were crashed or partitioned during channel funding catch up before healthy recovery
    /// probes (matching production `GossipActor` active sync on reconnect).
    pub(crate) fn sync_gossip(&mut self) -> Result<()> {
        if self.gossip_history.is_empty() {
            return Ok(());
        }
        self.gossip_catchup_pending = false;
        self.deliver_gossip_deltas(0)?;
        self.step()?;
        Ok(())
    }

    pub(crate) fn link(&self, a: usize, b: usize) -> bool {
        let nodes = self.nodes.borrow();
        nodes[a].connected.contains(&b) && nodes[b].connected.contains(&a)
    }

    pub(crate) fn node_available(&self, node: usize) -> bool {
        let nodes = self.nodes.borrow();
        nodes[node].node.is_some()
            && !nodes[node].storage_failed
            && self.disks[node].fatal_hit().is_none()
    }

    pub(crate) fn request<T>(
        &self,
        node: usize,
        command: impl FnOnce(RpcReplyPort<T>) -> FiberActorCommand,
    ) -> Result<oneshot::Receiver<T>> {
        let (reply, receiver) = oneshot::channel();
        let nodes = self.nodes.borrow();
        let node = nodes[node].node.as_ref().context("node is down")?;
        send(
            &node.actor,
            NetworkActorMessage::new_command(command(reply.into())),
        )?;
        Ok(receiver)
    }

    pub(crate) fn funding_aborted(&self, node: usize, channel: Hash256) -> bool {
        self.nodes.borrow()[node]
            .aborted_channels
            .contains(&channel)
    }

    pub(crate) fn store(&self, node: usize) -> Result<Store> {
        ensure!(
            self.node_available(node),
            "{} store unavailable",
            NAMES[node]
        );
        Ok(self.nodes.borrow()[node]
            .node
            .as_ref()
            .expect("available node")
            .store
            .clone())
    }

    pub(crate) fn actor(&self, node: usize) -> Result<ActorRef<NetworkActorMessage>> {
        ensure!(
            self.node_available(node),
            "{} actor unavailable",
            NAMES[node]
        );
        Ok(self.nodes.borrow()[node]
            .node
            .as_ref()
            .expect("available node")
            .actor
            .clone())
    }

    pub(crate) fn store_change_port(
        &self,
        node: usize,
    ) -> Result<Arc<fnn::store::store_impl::StoreChangePort>> {
        ensure!(
            self.node_available(node),
            "{} store_change_port unavailable",
            NAMES[node]
        );
        Ok(self.nodes.borrow()[node]
            .node
            .as_ref()
            .expect("available node")
            .store_change_port
            .clone())
    }

    pub(crate) fn chain_actor(&self, node: usize) -> Result<ActorRef<fnn::ckb::CkbChainMessage>> {
        ensure!(
            self.node_available(node),
            "{} chain_actor unavailable",
            NAMES[node]
        );
        Ok(self.nodes.borrow()[node]
            .node
            .as_ref()
            .expect("available node")
            .chain_actor
            .clone())
    }

    pub(crate) fn chain_client(
        &self,
        node: usize,
    ) -> Result<fnn::ckb::tests::test_utils::MockCkbChainClient> {
        ensure!(
            self.node_available(node),
            "{} chain_client unavailable",
            NAMES[node]
        );
        Ok(self.nodes.borrow()[node]
            .node
            .as_ref()
            .expect("available node")
            .chain_client
            .clone())
    }

    pub(crate) fn signing_events(&self, node: usize) -> Result<fnn::simulation::SigningEvents> {
        ensure!(
            self.node_available(node),
            "{} signing_events unavailable",
            NAMES[node]
        );
        Ok(self.nodes.borrow()[node]
            .node
            .as_ref()
            .expect("available node")
            .signing_events
            .clone())
    }

    pub(crate) fn reopen_offline_store(&self, node: usize) -> Result<Store> {
        ensure!(
            self.nodes.borrow()[node].node.is_none(),
            "{} is still online",
            NAMES[node]
        );
        open_store_with_migration(
            self.storage_root.join(NAMES[node]),
            true,
            0,
            Box::new(|_| false),
            Box::new(|_| {}),
        )
        .map_err(|error| anyhow!(error))
    }

    pub(crate) fn funding_record_absent(&self, node: usize, channel: Hash256) -> Result<bool> {
        let store = self.store(node)?;
        Ok(simulation::channel_records(&store, &channel).is_none())
    }

    pub(crate) fn channel(&self, node: usize, channel: &Hash256) -> Option<Rc<ChannelActorState>> {
        let nodes = self.nodes.borrow();
        if nodes[node].storage_failed || self.disks[node].fatal_hit().is_some() {
            return None;
        }
        let store = &nodes[node].node.as_ref()?.store;
        let records = simulation::channel_records(store, channel)?;
        let mut snapshots = self.snapshots.borrow_mut();
        let key = (node, *channel);
        if let Some(previous) = snapshots
            .get(&key)
            .filter(|previous| previous.records == records)
        {
            return Some(previous.state.clone());
        }
        // V2 deserialization verifies persisted signing state. Only repeat that work
        // when SQLite shows a new record.
        let state = Rc::new(records.decode());
        snapshots.insert(
            key,
            ChannelSnapshot {
                records,
                state: state.clone(),
            },
        );
        Some(state)
    }

    pub(crate) fn channel_online(&self, a: usize, b: usize, channel: &Hash256) -> bool {
        self.link(a, b)
            && [a, b].into_iter().all(|node| {
                self.channel(node, channel).is_some_and(|state| {
                    state.state == ChannelState::ChannelReady
                        && state.connectivity_state == ChannelConnectivityState::Online
                })
            })
    }

    pub(crate) fn payment_status(&self, from: usize, hash: Hash256) -> Option<PaymentStatus> {
        let nodes = self.nodes.borrow();
        if nodes[from].storage_failed || self.disks[from].fatal_hit().is_some() {
            return None;
        }
        let node = nodes[from].node.as_ref()?;
        node.store
            .get_payment_session(hash)
            .map(|session| session.effective_status(&node.store))
    }

    pub(crate) fn crash(&mut self, node: usize) {
        self.note(format_args!("crash {}", NAMES[node]));
        // Snapshot active hold-TLC deadlines before tearing down the node so
        // `HoldDeadlinePreservationOracle` can verify restart preserves original deadlines.
        if !self.nodes.borrow()[node].storage_failed && self.disks[node].fatal_hit().is_none() {
            if let Some(live) = self.nodes.borrow()[node].node.as_ref() {
                use fnn::fiber::channel::ChannelActorStateStore;
                let mut deadlines = self.recorded_hold_deadlines.borrow_mut();
                for (payment_hash, hold_tlcs) in live.store.get_node_hold_tlcs() {
                    for hold in hold_tlcs {
                        deadlines
                            .entry((node, payment_hash, hold.channel_id, hold.tlc_id))
                            .or_insert(hold.hold_expire_at);
                    }
                }
            }
        }
        self.snapshots
            .get_mut()
            .retain(|(owner, _), _| *owner != node);
        for idx in self.gossip_in_flight[node].drain(..) {
            self.gossip_cursors[node].unmark_delivered(idx);
        }
        let connected = {
            let mut nodes = self.nodes.borrow_mut();
            let slot = &mut nodes[node];
            slot.node = None;
            slot.settlement_observer = None;
            slot.pending_channels.clear();
            slot.broadcasts.clear();
            slot.storage_failed = false;
            std::mem::take(&mut slot.connected)
        };
        if let Some(towers) = &self.watchtowers {
            let tower = &towers[node];
            if tower.mode == TowerMode::BuiltIn {
                tower.actor.take();
                tower.store.take();
            }
        }
        if self.lsp_node == Some(node) {
            self.lsp_slot.borrow_mut().take();
        }
        self.world.crash(NAMES[node]);
        // A dialer can crash before Turmoil creates its TcpStream, leaving the
        // accepted socket on the surviving host without a FIN. Retire unfinished
        // connections explicitly; established sockets still close through TCP.
        for (&(local, remote), control) in &self.links {
            if remote == node && !connected.contains(&local) {
                control.reset();
            }
        }
    }

    pub(crate) fn restart(&mut self, node: usize) {
        self.note(format_args!("restart {}", NAMES[node]));
        self.world.bounce(NAMES[node]);
    }

    pub(crate) fn crash_watchtower(&mut self, node: usize) {
        let Some(name) = self.watchtowers.as_ref().and_then(|towers| {
            let tower = towers.get(node)?;
            if tower.mode == TowerMode::External {
                let server = towers.get(tower.server_index())?;
                server.actor.take();
                server.store.take();
                Some(tower.name())
            } else {
                None
            }
        }) else {
            return;
        };
        self.note(format_args!("crash watchtower {name}"));
        self.world.crash(name);
    }

    pub(crate) fn restart_watchtower(&mut self, node: usize) {
        let Some(name) = self.watchtowers.as_ref().and_then(|towers| {
            let tower = towers.get(node)?;
            (tower.mode == TowerMode::External).then_some(tower.name())
        }) else {
            return;
        };
        self.note(format_args!("restart watchtower {name}"));
        self.world.bounce(name);
    }

    pub(crate) fn set_tower_partition(&self, node: usize, partition: bool) -> Result<()> {
        let tower = &self.watchtowers.as_ref().context("watchtower controls")?[node];
        ensure!(
            tower.mode == TowerMode::External,
            "network partition requires an external tower"
        );
        let owner = NAMES[node];
        let name = tower.name();
        if partition {
            self.world.partition(owner, name);
            self.note(format_args!(
                "partition {owner}<->{name} external watchtower RPC"
            ));
        } else {
            self.world.repair(owner, name);
            self.note(format_args!(
                "repair {owner}<->{name} external watchtower RPC"
            ));
        }
        Ok(())
    }

    pub(crate) fn reset_link(&self, a: usize, b: usize) {
        self.links[&(a, b)].reset();
        self.links[&(b, a)].reset();
    }

    pub(crate) fn partition(&mut self, from: usize, to: usize, one_way: bool) {
        self.partitioned_links.insert((from, to));
        if one_way {
            self.world.partition_oneway(NAMES[from], NAMES[to]);
        } else {
            self.partitioned_links.insert((to, from));
            self.world.partition(NAMES[from], NAMES[to]);
        }
    }

    pub(crate) fn repair(&mut self, from: usize, to: usize, one_way: bool) {
        let mut repaired = self.partitioned_links.remove(&(from, to));
        if one_way {
            self.world.repair_oneway(NAMES[from], NAMES[to]);
        } else {
            repaired |= self.partitioned_links.remove(&(to, from));
            self.world.repair(NAMES[from], NAMES[to]);
        }
        if repaired {
            self.gossip_catchup_pending = true;
        }
    }

    pub(crate) fn crash_wallet(&mut self, wallet: usize) {
        self.note(format_args!("crash {}", WALLET_HOSTS[wallet]));
        {
            let mut wallets = self.wallets.borrow_mut();
            let slot = &mut wallets[wallet];
            slot.online = false;
            slot.commands = None;
        }
        self.world.crash(WALLET_HOSTS[wallet]);
    }

    pub(crate) fn restart_wallet(&mut self, wallet: usize) {
        self.note(format_args!("restart {}", WALLET_HOSTS[wallet]));
        self.world.bounce(WALLET_HOSTS[wallet]);
    }

    pub(crate) fn partition_wallet(&self, wallet: usize, partitioned: bool) -> Result<()> {
        let lsp = self.lsp_node.context("LSP node not configured")?;
        if partitioned {
            self.world.partition(WALLET_HOSTS[wallet], NAMES[lsp]);
            self.note(format_args!(
                "partition {}<->{} LSP RPC",
                WALLET_HOSTS[wallet], NAMES[lsp]
            ));
        } else {
            self.world.repair(WALLET_HOSTS[wallet], NAMES[lsp]);
            self.note(format_args!(
                "repair {}<->{} LSP RPC",
                WALLET_HOSTS[wallet], NAMES[lsp]
            ));
        }
        Ok(())
    }

    pub(crate) fn wallet_request<T>(
        &self,
        wallet: usize,
        command: impl FnOnce(oneshot::Sender<Result<T>>) -> WalletCommand,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let (reply, receiver) = oneshot::channel();
        let wallets = self.wallets.borrow();
        let sender = wallets[wallet]
            .commands
            .as_ref()
            .with_context(|| format!("{} is offline", WALLET_HOSTS[wallet]))?;
        sender
            .send(command(reply))
            .map_err(|_| anyhow!("{} command channel closed", WALLET_HOSTS[wallet]))?;
        Ok(receiver)
    }

    pub(crate) fn lsp_actor(&self) -> Result<ractor::ActorRef<fnn::lsp::LspServiceMessage>> {
        self.lsp_slot
            .borrow()
            .as_ref()
            .map(|handle| handle.actor.clone())
            .context("LSP service is offline")
    }

    /// Snapshot the latest signed local commitment transaction for `channel` on `node`
    /// with its resolved FundingLock (and optional UDT) cell deps, suitable for
    /// stale-commitment broadcast testing via `SimulatedChain::submit_raw_transaction`.
    #[allow(dead_code)]
    pub(crate) fn snapshot_commitment_tx(
        &self,
        node: usize,
        channel: &Hash256,
    ) -> Result<ckb_types::core::TransactionView> {
        let state = self
            .channel(node, channel)
            .with_context(|| format!("missing channel {channel} on {}", NAMES[node]))?;
        let tx = state.latest_commitment_transaction().with_context(|| {
            format!(
                "no local commitment transaction for channel {channel} on {}",
                NAMES[node]
            )
        })?;
        let cell_deps = fnn::ckb::contracts::get_cell_deps_sync(
            vec![fnn::ckb::contracts::Contract::FundingLock],
            &state.funding_udt_type_script,
        )
        .map_err(|err| anyhow!("resolve commitment cell deps: {err}"))?;
        let raw_tx = tx.raw().as_builder().cell_deps(cell_deps).build();
        Ok(tx.as_builder().raw(raw_tx).build().into_view())
    }

    /// Inject a batch of gossip updates directly into the target nodes' network actors.
    #[allow(dead_code)]
    pub(crate) fn inject_gossip(
        &mut self,
        targets: &[usize],
        messages: Vec<BroadcastMessageWithTimestamp>,
    ) -> Result<()> {
        if messages.is_empty() {
            return Ok(());
        }
        let nodes = self.nodes.borrow();
        for &target in targets {
            let Some(slot) = nodes.get(target) else {
                continue;
            };
            if slot.storage_failed {
                continue;
            }
            if let Some(node) = &slot.node {
                send(
                    &node.actor,
                    NetworkActorMessage::new_event(PublicNetworkEvent::GossipMessageUpdates(
                        GossipMessageUpdates::new(messages.clone()),
                    )),
                )?;
            }
        }
        Ok(())
    }

    /// Sample deterministic resource and DoS-bound metrics across all simulated nodes and LSP.
    #[allow(dead_code)]
    pub(crate) fn sample_resources(&self) -> Result<crate::oracle::ResourceSnapshot> {
        let mut snapshot = crate::oracle::ResourceSnapshot {
            sim_steps: self.step_count,
            ..Default::default()
        };
        let nodes = self.nodes.borrow();
        for node_idx in 0..self.peers.len() {
            let slot = &nodes[node_idx];
            if let Some(live) = slot.node.as_ref().filter(|_| !slot.storage_failed) {
                let states = live.store.get_all_channel_states();
                let open = states.iter().filter(|st| !st.is_closed()).count();
                let opening = states
                    .iter()
                    .filter(|st| !st.is_closed() && st.state != ChannelState::ChannelReady)
                    .count();
                snapshot.open_channels.insert(node_idx, open);
                snapshot
                    .pending_channels
                    .insert(node_idx, opening.max(slot.pending_channels.len()));
                snapshot
                    .actor_children
                    .insert(node_idx, live.actor.get_cell().get_children().len());
            }
            snapshot
                .sqlite_write_ops
                .insert(node_idx, self.disks[node_idx].write_ops());
            snapshot
                .sqlite_batch_commits
                .insert(node_idx, self.disks[node_idx].batch_commits());
            let db_path = self.storage_root.join(NAMES[node_idx]).join("data.sqlite");
            if db_path.exists() {
                let conn = rusqlite::Connection::open_with_flags(
                    &db_path,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                )
                .with_context(|| format!("sample_resources open {}", db_path.display()))?;
                let rows = conn
                    .query_row("SELECT count(*) FROM kv_store", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .with_context(|| {
                        format!("sample_resources count kv_store on {}", NAMES[node_idx])
                    })?;
                snapshot.store_rows.insert(node_idx, rows.max(0) as u64);
                let page_count = conn
                    .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))
                    .with_context(|| format!("sample_resources page_count on {}", NAMES[node_idx]))?
                    .max(0) as u64;
                let page_size = conn
                    .query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))
                    .with_context(|| format!("sample_resources page_size on {}", NAMES[node_idx]))?
                    .max(0) as u64;
                snapshot
                    .store_bytes
                    .insert(node_idx, page_count.saturating_mul(page_size));
            }
        }
        drop(nodes);

        if let Some(lsp_idx) = self.lsp_node {
            if self.node_available(lsp_idx) {
                let store = self.store(lsp_idx)?;
                let lsp_store = store.namespaced(NodeNamespace::lsp_metadata());
                snapshot.lsp_pending_deliveries = lsp_store
                    .list_pending_lsp_payment_deliveries()
                    .map_err(|err| {
                        anyhow!("sample_resources list_pending_lsp_payment_deliveries: {err}")
                    })?
                    .len();
                snapshot.lsp_registered_tenants = lsp_store
                    .list_tenants()
                    .map_err(|err| anyhow!("sample_resources list_tenants: {err}"))?
                    .len();
                if self.lsp_slot.borrow().is_some() {
                    // Count hosted tenant namespaces that currently have an online/syncing channel
                    // without injecting actor messages during a read-only sample.
                    snapshot.lsp_active_tenants = store
                        .hosted_tenant_namespaces()
                        .into_iter()
                        .filter(|ns| {
                            let ts = store.namespaced(ns.clone());
                            ts.get_all_channel_states().iter().any(|st| {
                                !st.is_closed()
                                    && st.connectivity_state != ChannelConnectivityState::Offline
                            })
                        })
                        .count();
                }
            }
        }
        Ok(snapshot)
    }

    /// Sample resources and also query `LspServiceMessage::GetStatus` for exact active/registered
    /// tenant counts (stepping the simulation until the LSP actor replies).
    #[allow(dead_code)]
    pub(crate) fn sample_resources_exact(&mut self) -> Result<crate::oracle::ResourceSnapshot> {
        let mut snapshot = self.sample_resources()?;
        if let Ok(actor) = self.lsp_actor() {
            let (tx, mut rx) = oneshot::channel();
            actor
                .send_message(LspServiceMessage::GetStatus(tx.into()))
                .map_err(|err| anyhow!("query LSP service status: {err}"))?;
            for _ in 0..200 {
                match rx.try_recv() {
                    Ok(status) => {
                        snapshot.lsp_active_tenants = status.active_tenants;
                        snapshot.lsp_registered_tenants = status.registered_tenants;
                        return Ok(snapshot);
                    }
                    Err(oneshot::error::TryRecvError::Empty) => {
                        self.step()?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            anyhow::bail!("timed out querying LspServiceMessage::GetStatus");
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use super::{simulation, Duration, Harness, HarnessOptions, Trace};

    #[test]
    fn listener_reaccepts_after_dialer_crashes_before_connect_returns() {
        simulation::run(
            34,
            || turmoil::since_epoch().map(|time| time.as_millis() as u64),
            || {
                let directory = tempfile::tempdir().unwrap();
                let mut harness = Harness::new(
                    34,
                    directory.path(),
                    Trace::default(),
                    &[(0, 1)],
                    HarnessOptions {
                        duration: Duration::from_secs(1),
                        tcp_capacity: None,
                        tower_mode: None,
                        funding_timeout_seconds: None,
                        lsp: None,
                        store_channel_cache_capacity: None,
                    },
                )
                .unwrap();
                for _ in 0..10 {
                    harness.step().unwrap();
                    if harness.nodes.borrow()[1].connected.contains(&0) {
                        break;
                    }
                }
                assert!(harness.nodes.borrow()[1].connected.contains(&0));
                assert!(!harness.link(0, 1));

                harness.crash(0);
                for _ in 0..5 {
                    harness.step().unwrap();
                }
                assert!(!harness.nodes.borrow()[1].connected.contains(&0));

                harness.restart(0);
                for _ in 0..40 {
                    harness.step().unwrap();
                    if harness.link(0, 1) {
                        break;
                    }
                }
                assert!(harness.link(0, 1));
            },
        );
    }

    #[test]
    fn gossip_respects_turmoil_partitions_and_syncs_unseen_deltas_after_heal() {
        use fnn::fiber::gossip::GossipMessageStore;
        use fnn::fiber::network::get_chain_hash;
        use fnn::fiber::types::BroadcastMessageWithTimestamp;
        use fnn::fiber::Privkey;
        use fnn::fiber_types::{AnnouncedNodeName, FeatureVector, NodeAnnouncement, UdtCfgInfos};

        simulation::run(
            42,
            || turmoil::since_epoch().map(|time| time.as_millis() as u64),
            || {
                let directory = tempfile::tempdir().unwrap();
                let mut harness = Harness::new(
                    42,
                    directory.path(),
                    Trace::default(),
                    &[(0, 1)],
                    HarnessOptions {
                        duration: Duration::from_secs(10),
                        tcp_capacity: None,
                        tower_mode: None,
                        funding_timeout_seconds: None,
                        lsp: None,
                        store_channel_cache_capacity: None,
                    },
                )
                .unwrap();
                for _ in 0..40 {
                    harness.step().unwrap();
                    if harness.link(0, 1) {
                        break;
                    }
                }
                assert!(harness.link(0, 1));

                let baseline_len = harness.gossip_history.len();
                let chain_hash = get_chain_hash();
                let now_ms = super::EPOCH.as_millis() as u64 + 10_000;
                let key_a = Privkey::from([0xA1; 32]);
                let key_b = Privkey::from([0xB2; 32]);
                let ann_a = NodeAnnouncement::new_signed(
                    AnnouncedNodeName([b'A'; 32]),
                    FeatureVector::default(),
                    Vec::new(),
                    &key_a,
                    chain_hash,
                    now_ms + 1,
                    0,
                    UdtCfgInfos(Vec::new()),
                    "0.0.0-test".to_owned(),
                );
                let ann_b = NodeAnnouncement::new_signed(
                    AnnouncedNodeName([b'B'; 32]),
                    FeatureVector::default(),
                    Vec::new(),
                    &key_b,
                    chain_hash,
                    now_ms + 2,
                    0,
                    UdtCfgInfos(Vec::new()),
                    "0.0.0-test".to_owned(),
                );

                // Partition A <-> B before A broadcasts `ann_a`.
                harness.partition(0, 1, false);
                harness.nodes.borrow_mut()[0].broadcasts.push(
                    BroadcastMessageWithTimestamp::NodeAnnouncement(ann_a.clone()),
                );
                harness.step().unwrap();
                harness.step().unwrap();

                let idx_a = baseline_len;
                assert!(harness.gossip_cursors[0].contains(idx_a));
                assert!(
                    !harness.gossip_cursors[1].contains(idx_a),
                    "partitioned node B must not receive A's broadcast"
                );
                assert!(harness
                    .store(0)
                    .unwrap()
                    .get_latest_node_announcement(&key_a.pubkey())
                    .is_some());
                assert!(
                    harness
                        .store(1)
                        .unwrap()
                        .get_latest_node_announcement(&key_a.pubkey())
                        .is_none(),
                    "partitioned node B's store must not contain A's announcement"
                );

                // Calling `sync_gossip()` while still partitioned must not cross the partition.
                harness.sync_gossip().unwrap();
                assert!(!harness.gossip_cursors[1].contains(idx_a));
                assert!(harness
                    .store(1)
                    .unwrap()
                    .get_latest_node_announcement(&key_a.pubkey())
                    .is_none());

                // B broadcasts `ann_b` while still partitioned from A.
                harness.nodes.borrow_mut()[1].broadcasts.push(
                    BroadcastMessageWithTimestamp::NodeAnnouncement(ann_b.clone()),
                );
                harness.step().unwrap();
                harness.step().unwrap();

                let idx_b = baseline_len + 1;
                assert!(harness.gossip_cursors[1].contains(idx_b));
                assert!(!harness.gossip_cursors[0].contains(idx_b));
                assert!(harness
                    .store(0)
                    .unwrap()
                    .get_latest_node_announcement(&key_b.pubkey())
                    .is_none());

                // Heal partition: each node must receive ONLY its unseen delta.
                harness.repair(0, 1, false);
                harness.step().unwrap();
                assert_eq!(harness.gossip_in_flight[0], vec![idx_b]);
                assert_eq!(harness.gossip_in_flight[1], vec![idx_a]);
                assert_eq!(harness.gossip_cursors[0].prefix, baseline_len + 2);
                assert!(harness.gossip_cursors[0].ahead.is_empty());
                assert_eq!(harness.gossip_cursors[1].prefix, baseline_len + 2);
                assert!(harness.gossip_cursors[1].ahead.is_empty());

                // Step once more so actors apply the delivered delta into their stores.
                harness.step().unwrap();
                assert!(harness
                    .store(0)
                    .unwrap()
                    .get_latest_node_announcement(&key_b.pubkey())
                    .is_some());
                assert!(harness
                    .store(1)
                    .unwrap()
                    .get_latest_node_announcement(&key_a.pubkey())
                    .is_some());

                // Subsequent `sync_gossip()` must deliver nothing (zero redundant replays).
                harness.sync_gossip().unwrap();
                assert!(harness.gossip_in_flight[0].is_empty());
                assert!(harness.gossip_in_flight[1].is_empty());
            },
        );
    }
}
