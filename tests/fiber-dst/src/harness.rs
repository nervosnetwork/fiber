use std::cell::RefCell;
use std::collections::BTreeMap;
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
use tokio::sync::oneshot;

use crate::prng::SimPrng;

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
    channel_id_cache: RefCell<ChannelIdCache>,
    pub(crate) recorded_hold_deadlines: RefCell<BTreeMap<(usize, Hash256, Hash256, u64), u64>>,
    pub(crate) hold_deadline_audit_watermarks: RefCell<HoldDeadlineWatermarks>,
    last_store_audit_batches: RefCell<Vec<u64>>,
    store_audit_counts: RefCell<Vec<u32>>,
    last_wt_audit_batches: RefCell<Vec<u64>>,
    wt_audit_counts: RefCell<Vec<u32>>,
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
    pub(crate) wallet_lock_hashes: Vec<[u8; 32]>,
    pub(crate) secrets: Vec<(String, String)>,
    pub(crate) step_count: u64,
    pub(crate) max_message_latency: Duration,
    pub(crate) node_frozen: Vec<tokio::sync::watch::Sender<bool>>,
    pub(crate) node_freeze_pauses: Vec<Arc<std::sync::atomic::AtomicU64>>,
    pub(crate) shadow: RefCell<crate::oracle::ShadowModel>,
    last_shadow_batches: RefCell<Vec<u64>>,
    pub(crate) invariant_engine: RefCell<crate::oracle::InvariantEngine>,
    partitioned_links: BTreeMap<(usize, usize), usize>,
    partitioned_towers: RefCell<BTreeMap<(usize, bool), usize>>,
    // A fixture can take ownership of peer advertisement delivery.
    pub(crate) captured_gossip: Option<Vec<(usize, BroadcastMessageWithTimestamp)>>,
}

type HoldDeadlineWatermarks = BTreeMap<usize, (u64, (u64, u64))>;
type ChannelIdCache = BTreeMap<usize, (u64, (u64, u64), Vec<Hash256>)>;

struct ChannelSnapshot {
    generation: u64,
    channel_version: (u64, u64),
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
    pub(crate) min_message_latency: Option<Duration>,
    pub(crate) max_message_latency: Option<Duration>,
    pub(crate) tower_mode: Option<TowerMode>,
    pub(crate) funding_timeout_seconds: Option<u64>,
    pub(crate) store_channel_cache_capacity: Option<usize>,
    pub(crate) disk_backed_storage: bool,
    pub(crate) diversify_node_config: bool,
    pub(crate) fiber_overrides: Option<crate::scenario::swarm::SwarmFiberOverrides>,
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
            fnn::ckb::tests::test_utils::SIMULATION_MOCK_CONTEXT
                .read()
                .expect("read simulation mock contracts context")
                .contracts_context
                .clone(),
        );
        let HarnessOptions {
            duration,
            tcp_capacity,
            min_message_latency,
            max_message_latency,
            tower_mode,
            funding_timeout_seconds,
            store_channel_cache_capacity,
            disk_backed_storage,
            diversify_node_config,
            fiber_overrides,
            lsp,
        } = options;
        let min_lat = min_message_latency.unwrap_or(Duration::from_millis(1));
        let max_lat = max_message_latency
            .unwrap_or(Duration::from_millis(4))
            .max(min_lat);
        let mut builder = turmoil::Builder::new();
        builder
            .rng_seed(seed)
            .epoch(UNIX_EPOCH + EPOCH)
            .tick_duration(TICK)
            .min_message_latency(min_lat)
            .max_message_latency(max_lat)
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
        let mut identities = SimPrng::from_seed(seed).fork("harness_identities");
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
            let mut towers = (0..count)
                .map(|node| Tower::new(node, mode, trace.clone()))
                .collect::<Vec<_>>();
            if let Some(server) = shared_watchtower {
                let server_gen = towers[server].server_generation();
                for tower in &mut towers {
                    tower.use_external_server(server, server_gen.clone());
                }
            }
            towers
        });
        let lsp_slot: LspSlot = Default::default();
        let lsp_node = lsp.as_ref().map(|setup| setup.lsp_node);
        let wallet_count = lsp.as_ref().map_or(0, |setup| setup.wallet_count);
        let wallets: Wallets = Rc::new(RefCell::new(
            (0..wallet_count).map(|_| WalletSlot::default()).collect(),
        ));
        let mut disks = Vec::with_capacity(count);
        let node_frozen: Vec<_> = (0..count)
            .map(|_| tokio::sync::watch::Sender::new(false))
            .collect();
        let node_freeze_pauses: Vec<_> = (0..count)
            .map(|_| Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .collect();
        let mut secrets: Vec<(String, String)> = Vec::new();
        let mut wallet_dirs: Vec<PathBuf> = Vec::new();
        let mut wallet_lock_hashes: Vec<[u8; 32]> = Vec::new();
        for (index, key) in keys.into_iter().enumerate() {
            secrets.push((
                format!("node_{}_privkey", NAMES[index]),
                hex::encode([(index + 1) as u8; 32]),
            ));
            let path = path.join(NAMES[index]);
            let disk = if disk_backed_storage {
                SimulatedDisk::new(&path)
            } else {
                SimulatedDisk::new_in_memory(&path)
            }
            .map_err(|error| anyhow!(error))?;
            disk.set_enforce_exclusive_writer(true);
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
                entropy: identities.random_array::<32>(),
                path,
                chain: chain.clone(),
                access: chain_access[index].clone(),
                disk,
                nodes: nodes.clone(),
                trace: trace.clone(),
                watchtower: watchtowers.as_ref().map(|controls| controls[index].clone()),
                funding_timeout_seconds,
                store_channel_cache_capacity,
                diversify_node_config,
                fiber_overrides,
                lsp: lsp_cfg,
                frozen: node_frozen[index].clone(),
                freeze_pauses: node_freeze_pauses[index].clone(),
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
                let wallet_funding_key = Privkey::from(funding_bytes);
                let wallet_lock_hash: [u8; 32] =
                    SimulatedChain::wallet_lock_script(wallet_funding_key.clone())
                        .calc_script_hash()
                        .unpack();
                wallet_lock_hashes.push(wallet_lock_hash);
                let wallet = WalletHost {
                    index: wallet_index,
                    root_key,
                    funding_key: wallet_funding_key,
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
                let disk = if disk_backed_storage {
                    SimulatedDisk::new(&store_path)
                } else {
                    SimulatedDisk::new_in_memory(&store_path)
                }
                .map_err(|error| anyhow!(error))?;
                disk.set_enforce_exclusive_writer(true);
                watchtower_disks.push(disk.clone());
                let chain = chain.clone();
                let key = if shared_watchtower == Some(node) {
                    secrets.push((
                        "shared_watchtower_privkey".to_string(),
                        hex::encode([0x57; 32]),
                    ));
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
            channel_id_cache: RefCell::default(),
            recorded_hold_deadlines: RefCell::default(),
            hold_deadline_audit_watermarks: RefCell::default(),
            last_store_audit_batches: RefCell::new(vec![0; count]),
            store_audit_counts: RefCell::new(vec![0; count]),
            last_wt_audit_batches: RefCell::new(vec![0; count]),
            wt_audit_counts: RefCell::new(vec![0; count]),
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
            wallet_lock_hashes,
            secrets,
            step_count: 0,
            max_message_latency: max_lat,
            node_frozen,
            node_freeze_pauses,
            shadow: RefCell::new(crate::oracle::ShadowModel::default()),
            last_shadow_batches: RefCell::new(vec![0; count]),
            invariant_engine: RefCell::new(crate::oracle::InvariantEngine::new()),
            partitioned_links: BTreeMap::new(),
            partitioned_towers: RefCell::new(BTreeMap::new()),
            captured_gossip: None,
        })
    }

    pub(crate) fn note(&self, event: impl std::fmt::Display) {
        let ms = self.world.elapsed().as_millis();
        self.trace
            .push_formatted(format_args!("driver +{ms:05}ms {event}"));
    }

    /// Format a TigerBeetle-style compact single-line-per-node cluster state summary for failure
    /// diagnostics without mutating simulation state or injecting disk faults.
    pub(crate) fn dump_cluster_table(&self) -> String {
        use std::fmt::Write as _;
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
        let ms = self.world.elapsed().as_millis();
        let tip = self.chain.tip_number();
        let min_fee = self.chain.min_fee_rate();
        let mut out = String::new();
        let _ = writeln!(
            out,
            "=== Cluster State @ +{ms}ms (step={}, tip=#{tip}, min_fee_rate={min_fee}) ===",
            self.step_count
        );
        let _ = writeln!(
            out,
            "Node | Status  | Gen | Links        | Ready | Closed | InflightTLC | Hold | Writes | Batches | DiskFault"
        );
        let nodes = self.nodes.borrow();
        for (idx, slot) in nodes.iter().enumerate().take(self.peers.len()) {
            let name = NAMES[idx];
            let status = if slot.storage_failed {
                "DB_FAIL"
            } else if slot.node.is_some() {
                "ONLINE"
            } else {
                "OFFLINE"
            };
            let links: String = slot
                .connected
                .iter()
                .filter_map(|&p| NAMES.get(p).copied())
                .collect::<Vec<_>>()
                .join(",");
            let (status, ready, closed, inflight_tlcs, holds) =
                if let Some(live) = slot.node.as_ref().filter(|_| {
                    !slot.storage_failed && self.disks[idx].fatal_hit().is_none()
                }) {
                    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let states = live.store.get_all_channel_states();
                        let ready = states
                            .iter()
                            .filter(|s| s.state == ChannelState::ChannelReady)
                            .count();
                        let closed = states.iter().filter(|s| s.is_closed()).count();
                        let tlcs: usize = states
                            .iter()
                            .map(|s| {
                                s.tlc_state.offered_tlcs.tlcs.len()
                                    + s.tlc_state.received_tlcs.tlcs.len()
                            })
                            .sum();
                        let holds: usize = live
                            .store
                            .get_node_hold_tlcs()
                            .values()
                            .map(Vec::len)
                            .sum();
                        (ready, closed, tlcs, holds)
                    })) {
                        Ok((r, c, t, h)) => (status, r, c, t, h),
                        Err(_) => ("POISON", 0, 0, 0, 0),
                    }
                } else {
                    (status, 0, 0, 0, 0)
                };
            let disk_fault = self.disks[idx]
                .fatal_hit()
                .or_else(|| self.disks[idx].armed())
                .map(|f| format!("{f:?}"))
                .unwrap_or_else(|| "none".to_string());
            let _ = writeln!(
                out,
                "{name:<4} | {status:<7} | {:>3} | {links:<12} | {:>5} | {:>6} | {:>11} | {:>4} | {:>6} | {:>7} | {disk_fault}",
                slot.generation,
                ready,
                closed,
                inflight_tlcs,
                holds,
                self.disks[idx].write_ops(),
                self.disks[idx].batch_commits(),
            );
        }
        out
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.world.elapsed()
    }

    pub(crate) fn set_base_drop_rate_ppm(&self, seed: u64, ppm: u64) {
        let mut rng = SimPrng::from_seed(seed).fork("wan_base_drop");
        for control in self.links.values() {
            control.set_base_drop_rate(ppm, rng.next_u64());
        }
    }

    pub(crate) fn total_base_drop_hits(&self) -> u64 {
        self.links.values().map(LinkControl::base_drop_hits).sum()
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
        // Production GossipActor now replicates signed advertisements over simulated Turmoil TCP.
        // Drain local broadcast notifications only when a fixture explicitly captures them.
        {
            let mut nodes = self.nodes.borrow_mut();
            if let Some(captured) = &mut self.captured_gossip {
                captured.extend(nodes.iter_mut().enumerate().flat_map(|(node, slot)| {
                    std::mem::take(&mut slot.broadcasts)
                        .into_iter()
                        .map(move |message| (node, message))
                }));
            } else {
                for slot in nodes.iter_mut() {
                    slot.broadcasts.clear();
                }
            }
        }
        // Check surviving hold-TLC deadlines live mid-run (not only at quiescence where
        // `LivenessOracle` has already drained all holds).
        if self.step_count.is_multiple_of(16) && !self.recorded_hold_deadlines.borrow().is_empty() {
            crate::oracle::HoldDeadlinePreservationOracle::audit(self)?;
        }
        self.audit_midrun_storage_and_recovery()?;
        self.audit_shadow_model_incremental()?;
        self.invariant_engine.borrow_mut().check_tick(self)?;
        Ok(())
    }

    /// Freeze or unfreeze `node` (`SIGSTOP`/GC/VM live-migration analog): pauses peer/gossip
    /// frame delivery and watchtower event forwarding WITHOUT closing TCP connections while
    /// virtual time and CKB block height continue advancing.
    pub(crate) fn set_node_frozen(&mut self, node: usize, frozen: bool) {
        if let Some(tx) = self.node_frozen.get(node) {
            tx.send_replace(frozen);
            self.note(format_args!(
                "{} {}",
                if frozen { "freeze" } else { "unfreeze" },
                NAMES[node]
            ));
        }
    }

    /// Whether `node` is currently frozen via [`Self::set_node_frozen`].
    #[allow(dead_code)]
    pub(crate) fn is_node_frozen(&self, node: usize) -> bool {
        self.node_frozen
            .get(node)
            .is_some_and(|tx| *tx.borrow())
    }

    /// Forget tracked online [`crate::oracle::ShadowModel`] state for `(node, channel_id)` when a
    /// probe intentionally injects an offline `Stale` or synthetic `Closed` mutation.
    pub(crate) fn invalidate_shadow_channel(&self, node: usize, channel_id: &Hash256) {
        self.shadow.borrow_mut().invalidate_channel(node, channel_id);
        self.invariant_engine
            .borrow_mut()
            .invalidate_channel(node, channel_id);
    }

    /// Forget tracked online [`crate::oracle::ShadowModel`] invoice state for `(node, hash)` when
    /// a probe intentionally resets an invoice status in SQLite to simulate a pre-transition crash.
    pub(crate) fn invalidate_shadow_invoice(&self, node: usize, payment_hash: &Hash256) {
        self.shadow
            .borrow_mut()
            .invalidate_invoice(node, payment_hash);
    }

    /// Forget all tracked online [`crate::oracle::ShadowModel`] state for `node` when a probe
    /// intentionally rolls back `node`'s disk via `restore_disk_snapshot`.
    pub(crate) fn invalidate_shadow_node(&self, node: usize) {
        self.shadow.borrow_mut().invalidate_node(node);
        self.invariant_engine.borrow_mut().invalidate_node(node);
    }

    /// Incrementally audit the global online [`crate::oracle::ShadowModel`] whenever a live node
    /// commits new SQLite batches (every 64 steps; individual `channel()` / `payment_status()`
    /// reads are already audited live on every call), catching transient illegal `ChannelState`,
    /// `PaymentStatus`, and `CkbInvoiceStatus` regressions before they can self-heal.
    fn audit_shadow_model_incremental(&self) -> Result<()> {
        if let Some(err) = self.shadow.borrow().first_violation() {
            anyhow::bail!("{err}");
        }
        if !self.step_count.is_multiple_of(64) {
            return Ok(());
        }
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
        let mut last_batches = self.last_shadow_batches.borrow_mut();
        let mut shadow = self.shadow.borrow_mut();
        for node in 0..self.peers.len() {
            if !self.node_available(node) || self.disks[node].fatal_hit().is_some() {
                continue;
            }
            let batches = self.disks[node].batch_commits();
            if batches == last_batches[node] {
                continue;
            }
            last_batches[node] = batches;
            if let Ok(store) = self.store(node) {
                shadow.audit_store(node, &store)?;
            }
        }
        Ok(())
    }

    /// Force an immediate full audit of all available nodes against the online `ShadowModel`.
    pub(crate) fn audit_shadow_model_now(&self) -> Result<()> {
        if let Some(err) = self.shadow.borrow().first_violation() {
            anyhow::bail!("{err}");
        }
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
        let mut shadow = self.shadow.borrow_mut();
        for node in 0..self.peers.len() {
            if !self.node_available(node) || self.disks[node].fatal_hit().is_some() {
                continue;
            }
            if let Ok(store) = self.store(node) {
                shadow.audit_store(node, &store)?;
            }
        }
        Ok(())
    }

    /// Continuous mid-run cross-prefix SQLite verification across root stores, hosted tenant
    /// namespaces, and external watchtowers. Uses an adaptive batch stride (`64 -> 128 -> 256 ->
    /// 512 -> 1024` for nodes, `16 -> 32 -> 64` for watchtowers) so small runs audit frequently
    /// while 1,900+ payment waves avoid O(N^2) full-DB scans (full end-of-run audit still runs).
    fn audit_midrun_storage_and_recovery(&self) -> Result<()> {
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();

        for (node, name) in NAMES.iter().enumerate().take(self.peers.len()) {
            if !self.node_available(node) || self.disks[node].fatal_hit().is_some() {
                continue;
            }
            let batches = self.disks[node].batch_commits();
            let last = self.last_store_audit_batches.borrow()[node];
            let count = self.store_audit_counts.borrow()[node];
            let stride = (64u64 << (count / 6).min(4)).min(1024);
            if batches.saturating_sub(last) < stride {
                continue;
            }
            self.last_store_audit_batches.borrow_mut()[node] = batches;
            self.store_audit_counts.borrow_mut()[node] = count.saturating_add(1);
            let store = self.store(node)?;
            simulation::verify_all_store_invariants(&store).map_err(|err| {
                anyhow!(
                    "MidRunStorageChecker: node {name} violated cross-prefix store invariants at batch_commits={batches}: {err}",
                )
            })?;
            for ns in store.hosted_tenant_namespaces() {
                let tstore = store.namespaced(ns.clone());
                simulation::verify_all_store_invariants(&tstore).map_err(|err| {
                    anyhow!(
                        "MidRunStorageChecker: node {name} tenant {ns:?} violated cross-prefix store invariants at batch_commits={batches}: {err}",
                    )
                })?;
            }
        }
        if let Some(towers) = &self.watchtowers {
            for (idx, tower) in towers.iter().enumerate().take(self.peers.len()) {
                if tower.mode != TowerMode::External {
                    continue;
                }
                let Some(disk) = self.watchtower_disks.get(idx).or_else(|| {
                    (self.watchtower_disks.len() == 1).then(|| &self.watchtower_disks[0])
                }) else {
                    continue;
                };
                if disk.fatal_hit().is_some() {
                    continue;
                }
                let batches = disk.batch_commits();
                let last = self.last_wt_audit_batches.borrow()[idx];
                let count = self.wt_audit_counts.borrow()[idx];
                let stride = (16u64 << (count / 6).min(2)).min(64);
                if batches.saturating_sub(last) < stride {
                    continue;
                }
                self.last_wt_audit_batches.borrow_mut()[idx] = batches;
                self.wt_audit_counts.borrow_mut()[idx] = count.saturating_add(1);
                if let Some(tstore) = tower.store.borrow().clone() {
                    simulation::verify_all_store_invariants(&tstore).map_err(|err| {
                        anyhow!(
                            "MidRunStorageChecker: external watchtower {} violated store invariants at batch_commits={batches}: {err}",
                            tower.name()
                        )
                    })?;
                }
            }
        }
        Ok(())
    }
    /// signed gossip advertisements and active/passive sync queries propagate across online links.
    pub(crate) fn sync_gossip(&mut self) -> Result<()> {
        let lat_ticks =
            (self.max_message_latency.as_millis() as usize / TICK.as_millis() as usize).max(1);
        for round in 0..3 {
            {
                let nodes = self.nodes.borrow();
                for slot in nodes.iter() {
                    if !slot.storage_failed {
                        if let Some(gossip) = slot.node.as_ref().and_then(|n| n.gossip.as_ref()) {
                            let _ = gossip.tick_maintenance();
                        }
                    }
                }
            }
            let ticks = if round == 0 {
                (lat_ticks * 2).max(12)
            } else {
                (lat_ticks + 4).max(8)
            };
            for _ in 0..ticks {
                self.step()?;
            }
        }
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

    /// Clear any recorded clean-crash recovery digest for `node` when a probe intentionally
    /// mutates the node's offline store before restarting it.
    pub(crate) fn invalidate_pre_crash_recovery_expectation(&self, node: usize) {
        self.nodes.borrow_mut()[node].pre_crash_recovery_expectation = None;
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
        let generation = nodes[node].generation;
        let channel_version = self.disks[node].channel_version(channel);
        let key = (node, *channel);
        {
            let snapshots = self.snapshots.borrow();
            if let Some(previous) = snapshots.get(&key).filter(|previous| {
                previous.generation == generation && previous.channel_version == channel_version
            }) {
                return Some(previous.state.clone());
            }
        }
        let Some(records) = simulation::channel_records(store, channel) else {
            self.snapshots.borrow_mut().remove(&key);
            return None;
        };
        let mut snapshots = self.snapshots.borrow_mut();
        if let Some(previous) = snapshots.get_mut(&key) {
            if previous.records == records {
                previous.generation = generation;
                previous.channel_version = channel_version;
                return Some(previous.state.clone());
            }
        }
        // V2 deserialization verifies persisted signing state. Only repeat that work
        // when SQLite shows a new record.
        let state = Rc::new(records.decode());
        let _ = self
            .shadow
            .borrow_mut()
            .observe_channel(node, *channel, state.state);
        snapshots.insert(
            key,
            ChannelSnapshot {
                generation,
                channel_version,
                records,
                state: state.clone(),
            },
        );
        Some(state)
    }

    pub(crate) fn channel_ready_ids(&self, node: usize) -> Vec<Hash256> {
        let nodes = self.nodes.borrow();
        if node >= nodes.len()
            || nodes[node].storage_failed
            || self.disks[node].fatal_hit().is_some()
        {
            return Vec::new();
        }
        let Some(live) = nodes[node].node.as_ref() else {
            return Vec::new();
        };
        let generation = nodes[node].generation;
        let list_version = self.disks[node].channel_list_version();
        {
            let cache = self.channel_id_cache.borrow();
            if let Some((cached_gen, cached_ver, ids)) = cache.get(&node) {
                if *cached_gen == generation && *cached_ver == list_version {
                    return ids.clone();
                }
            }
        }
        let mut ids: Vec<Hash256> = live
            .store
            .get_channel_states(None)
            .into_iter()
            .filter_map(|(_, ch, state)| (state == ChannelState::ChannelReady).then_some(ch))
            .collect();
        ids.sort_unstable();
        self.channel_id_cache
            .borrow_mut()
            .insert(node, (generation, list_version, ids.clone()));
        ids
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
        let status = node
            .store
            .get_payment_session(hash)
            .map(|session| session.effective_status(&node.store));
        if let Some(st) = status {
            let _ = self.shadow.borrow_mut().observe_payment(from, hash, st);
        }
        status
    }

    pub(crate) fn crash(&mut self, node: usize) {
        if let Some(tx) = self.node_frozen.get(node) {
            tx.send_replace(false);
        }
        self.note(format_args!("crash {}", NAMES[node]));
        // Snapshot active hold-TLC deadlines and clean-crash logical digest before tearing down
        // the node so `HoldDeadlinePreservationOracle` and `RecoveryEquivalenceChecker` can verify
        // restart fidelity without touching SQLite before the real node boots.
        let mut pre_crash_expectation: Option<(String, u64)> = None;
        if !self.nodes.borrow()[node].storage_failed && self.disks[node].fatal_hit().is_none() {
            let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
            if let Some(live) = self.nodes.borrow()[node].node.as_ref() {
                use fnn::fiber::channel::ChannelActorStateStore;
                pre_crash_expectation = Some((
                    simulation::store_logical_digest(&live.store),
                    self.disks[node].power_loss_count(),
                ));
                let mut deadlines = self.recorded_hold_deadlines.borrow_mut();
                for (payment_hash, hold_tlcs) in live.store.get_node_hold_tlcs() {
                    for hold in hold_tlcs {
                        deadlines
                            .entry((node, payment_hash, hold.channel_id, hold.tlc_id))
                            .or_insert(hold.hold_expire_at);
                    }
                }
                if self.lsp_node == Some(node) {
                    for ns in live.store.hosted_tenant_namespaces() {
                        let tstore = live.store.namespaced(ns);
                        for (payment_hash, hold_tlcs) in tstore.get_node_hold_tlcs() {
                            for hold in hold_tlcs {
                                deadlines
                                    .entry((node, payment_hash, hold.channel_id, hold.tlc_id))
                                    .or_insert(hold.hold_expire_at);
                            }
                        }
                    }
                }
            }
        }
        self.snapshots
            .get_mut()
            .retain(|(owner, _), _| *owner != node);
        self.channel_id_cache.get_mut().remove(&node);
        let connected = {
            let mut nodes = self.nodes.borrow_mut();
            let slot = &mut nodes[node];
            slot.node = None;
            slot.settlement_observer = None;
            slot.pending_channels.clear();
            slot.broadcasts.clear();
            slot.storage_failed = false;
            slot.pre_crash_recovery_expectation = pre_crash_expectation;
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

    pub(crate) fn snapshot_offline_hold_deadlines(&self, node: usize) {
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
        let Ok(store) = self.reopen_offline_store(node) else {
            return;
        };
        use fnn::fiber::channel::ChannelActorStateStore;
        let mut deadlines = self.recorded_hold_deadlines.borrow_mut();
        for (payment_hash, hold_tlcs) in store.get_node_hold_tlcs() {
            for hold in hold_tlcs {
                deadlines
                    .entry((node, payment_hash, hold.channel_id, hold.tlc_id))
                    .or_insert(hold.hold_expire_at);
            }
        }
        if self.lsp_node == Some(node) {
            for ns in store.hosted_tenant_namespaces() {
                let tstore = store.namespaced(ns);
                for (payment_hash, hold_tlcs) in tstore.get_node_hold_tlcs() {
                    for hold in hold_tlcs {
                        deadlines
                            .entry((node, payment_hash, hold.channel_id, hold.tlc_id))
                            .or_insert(hold.hold_expire_at);
                    }
                }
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
                server.bump_server_generation();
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

    pub(crate) fn set_tower_partition(
        &self,
        node: usize,
        one_way: bool,
        partition: bool,
    ) -> Result<()> {
        let tower = &self.watchtowers.as_ref().context("watchtower controls")?[node];
        ensure!(
            tower.mode == TowerMode::External,
            "network partition requires an external tower"
        );
        let owner = NAMES[node];
        let name = tower.name();
        let mut counts = self.partitioned_towers.borrow_mut();
        if partition {
            let first_fwd = {
                let c = counts.entry((node, true)).or_insert(0);
                *c += 1;
                *c == 1
            };
            if one_way {
                if first_fwd {
                    self.world.partition_oneway(owner, name);
                    self.note(format_args!(
                        "partition {owner}->{name} external watchtower RPC (one-way)"
                    ));
                }
            } else {
                let first_rev = {
                    let c = counts.entry((node, false)).or_insert(0);
                    *c += 1;
                    *c == 1
                };
                if first_fwd {
                    self.world.partition_oneway(owner, name);
                }
                if first_rev {
                    self.world.partition_oneway(name, owner);
                }
                if first_fwd || first_rev {
                    self.note(format_args!(
                        "partition {owner}<->{name} external watchtower RPC"
                    ));
                }
            }
        } else {
            let repair_fwd = match counts.get_mut(&(node, true)) {
                Some(c) if *c > 1 => {
                    *c -= 1;
                    false
                }
                Some(_) => {
                    counts.remove(&(node, true));
                    true
                }
                None => false,
            };
            if one_way {
                if repair_fwd {
                    self.world.repair_oneway(owner, name);
                    self.note(format_args!(
                        "repair {owner}->{name} external watchtower RPC (one-way)"
                    ));
                }
            } else {
                let repair_rev = match counts.get_mut(&(node, false)) {
                    Some(c) if *c > 1 => {
                        *c -= 1;
                        false
                    }
                    Some(_) => {
                        counts.remove(&(node, false));
                        true
                    }
                    None => false,
                };
                if repair_fwd {
                    self.world.repair_oneway(owner, name);
                }
                if repair_rev {
                    self.world.repair_oneway(name, owner);
                }
                if repair_fwd || repair_rev {
                    self.note(format_args!(
                        "repair {owner}<->{name} external watchtower RPC"
                    ));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn reset_link(&self, a: usize, b: usize) {
        self.links[&(a, b)].reset();
        self.links[&(b, a)].reset();
    }

    pub(crate) fn partition(&mut self, from: usize, to: usize, one_way: bool) {
        let first_fwd = {
            let count = self.partitioned_links.entry((from, to)).or_insert(0);
            *count += 1;
            *count == 1
        };
        if one_way {
            if first_fwd {
                self.world.partition_oneway(NAMES[from], NAMES[to]);
            }
        } else {
            let first_rev = {
                let count = self.partitioned_links.entry((to, from)).or_insert(0);
                *count += 1;
                *count == 1
            };
            if first_fwd {
                self.world.partition_oneway(NAMES[from], NAMES[to]);
            }
            if first_rev {
                self.world.partition_oneway(NAMES[to], NAMES[from]);
            }
        }
    }

    pub(crate) fn repair(&mut self, from: usize, to: usize, one_way: bool) -> bool {
        let repair_fwd = match self.partitioned_links.get_mut(&(from, to)) {
            Some(count) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => {
                self.partitioned_links.remove(&(from, to));
                true
            }
            None => false,
        };
        if one_way {
            if repair_fwd {
                self.world.repair_oneway(NAMES[from], NAMES[to]);
            }
            repair_fwd
        } else {
            let repair_rev = match self.partitioned_links.get_mut(&(to, from)) {
                Some(count) if *count > 1 => {
                    *count -= 1;
                    false
                }
                Some(_) => {
                    self.partitioned_links.remove(&(to, from));
                    true
                }
                None => false,
            };
            if repair_fwd {
                self.world.repair_oneway(NAMES[from], NAMES[to]);
            }
            if repair_rev {
                self.world.repair_oneway(NAMES[to], NAMES[from]);
            }
            repair_fwd || repair_rev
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
        // Guard oracle inspection queries so `get_all_channel_states`, `open_readonly_connection`,
        // and LSP metadata scans never trip armed disk faults or self-pollute `sqlite_read_ops`.
        let _fault_guard = crate::sqlite_vfs::DriverFaultGuard::new();
        let mut snapshot = crate::oracle::ResourceSnapshot {
            sim_steps: self.step_count,
            ..Default::default()
        };
        for node_idx in 0..self.peers.len() {
            snapshot
                .sqlite_write_ops
                .insert(node_idx, self.disks[node_idx].write_ops());
            snapshot
                .sqlite_read_ops
                .insert(node_idx, self.disks[node_idx].read_ops());
            snapshot
                .store_logical_reads
                .insert(node_idx, self.disks[node_idx].logical_read_ops());
            snapshot
                .sqlite_batch_commits
                .insert(node_idx, self.disks[node_idx].batch_commits());
        }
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
            let db_path = self.storage_root.join(NAMES[node_idx]).join("data.sqlite");
            if crate::sqlite_vfs::db_exists(&db_path) {
                let conn = crate::sqlite_vfs::open_readonly_connection(&db_path)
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
                        min_message_latency: None,
                        max_message_latency: None,
                        tower_mode: None,
                        funding_timeout_seconds: None,
                        lsp: None,
                        store_channel_cache_capacity: None,
                        disk_backed_storage: false,
                        diversify_node_config: false,
                        fiber_overrides: None,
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
                        min_message_latency: None,
                        max_message_latency: None,
                        tower_mode: None,
                        funding_timeout_seconds: None,
                        lsp: None,
                        store_channel_cache_capacity: None,
                        disk_backed_storage: false,
                        diversify_node_config: false,
                        fiber_overrides: None,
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
                harness.sync_gossip().unwrap();

                let chain_hash = get_chain_hash();
                let now_ms = super::EPOCH.as_millis() as u64 + 10_000;
                let key_a = Privkey::from([0xA1; 32]);
                let key_b = Privkey::from([0xB2; 32]);
                let ann_a = NodeAnnouncement::new_signed(
                    AnnouncedNodeName([b'A'; 32]),
                    FeatureVector::default(),
                    vec!["/ip4/1.2.3.4/tcp/8228".parse().unwrap()],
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
                    vec!["/ip4/1.2.3.5/tcp/8228".parse().unwrap()],
                    &key_b,
                    chain_hash,
                    now_ms + 2,
                    0,
                    UdtCfgInfos(Vec::new()),
                    "0.0.0-test".to_owned(),
                );

                // Partition A <-> B before A broadcasts `ann_a` through its real GossipActor.
                harness.partition(0, 1, false);
                let gossip_a = harness.nodes.borrow()[0]
                    .node
                    .as_ref()
                    .unwrap()
                    .gossip
                    .clone()
                    .expect("real GossipActor must be wired");
                let gossip_b = harness.nodes.borrow()[1]
                    .node
                    .as_ref()
                    .unwrap()
                    .gossip
                    .clone()
                    .expect("real GossipActor must be wired");
                gossip_a
                    .try_broadcast(vec![BroadcastMessageWithTimestamp::NodeAnnouncement(
                        ann_a.clone(),
                    )])
                    .unwrap();
                harness.sync_gossip().unwrap();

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

                // B broadcasts `ann_b` while still partitioned from A.
                gossip_b
                    .try_broadcast(vec![BroadcastMessageWithTimestamp::NodeAnnouncement(
                        ann_b.clone(),
                    )])
                    .unwrap();
                harness.sync_gossip().unwrap();
                assert!(harness
                    .store(0)
                    .unwrap()
                    .get_latest_node_announcement(&key_b.pubkey())
                    .is_none());

                // Heal partition: real GossipActor over Turmoil TCP must sync unseen announcements
                // in both directions once the link reconnects.
                harness.repair(0, 1, false);
                harness.reset_link(0, 1);
                harness.reset_link(1, 0);
                for _ in 0..4 {
                    harness.sync_gossip().unwrap();
                    if harness
                        .store(0)
                        .unwrap()
                        .get_latest_node_announcement(&key_b.pubkey())
                        .is_some()
                        && harness
                            .store(1)
                            .unwrap()
                            .get_latest_node_announcement(&key_a.pubkey())
                            .is_some()
                    {
                        break;
                    }
                }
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
            },
        );
    }
}
