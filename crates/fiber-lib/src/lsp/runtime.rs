#[cfg(feature = "watchtower")]
use std::sync::OnceLock;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use async_trait::async_trait;
use ckb_types::packed::Script;
use futures::stream::{FuturesUnordered, StreamExt};
use ractor::{ActorCell, ActorRef, ActorStatus};
use tokio::sync::{mpsc, RwLock};

use crate::ckb::{
    client::{CkbChainClient, CkbRpcClient},
    CkbChainMessage,
};
use crate::fiber::{
    graph::NetworkGraph,
    network::{
        start_hosted_tenant_actor, FiberActorCommand, FiberActorMessage, FiberActorRef,
        NetworkActorMessage,
    },
    types::pubkey_from_tentacle,
    FiberConfig,
};
use crate::fiber_types::Pubkey;
use crate::store::{NodeNamespace, Store};

use crate::rpc::tenant::{HostedTenantRpcContext, TenantRuntimeLease};

use super::{HostedTenantRecord, LspConfig, TenantId};

const IDLE_CHECK_TIMEOUT_MS: u64 = 5_000;
const DEFAULT_EVICTION_PASS_BUDGET: std::time::Duration = std::time::Duration::from_millis(500);
const STOP_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// A running tenant-scoped Fiber runtime. It reuses the channel/payment
/// coordinator but has no listening P2P endpoint or gossip service.
pub struct HostedTenantRuntime {
    /// Local Fiber protocol identity. The runtime is not a public network node.
    pub tenant_pubkey: Pubkey,
    generation: u64,
    runtime_actor: FiberActorRef,
    pub public_network_actor: Option<ActorRef<NetworkActorMessage>>,
    rpc_context: Option<HostedTenantRpcContext>,
}

async fn is_actor_idle_within(runtime_actor: FiberActorRef, timeout_ms: u64) -> Result<(), String> {
    let activity = ractor::call_t!(
        runtime_actor,
        |reply| FiberActorMessage::new_command(FiberActorCommand::GetHostedTenantActivity(reply)),
        timeout_ms
    )
    .map_err(|error| format!("failed to inspect hosted tenant activity: {error}"))?;
    if activity.is_idle() {
        Ok(())
    } else {
        Err(format!(
            "hosted tenant runtime is busy: {} in-flight payments, {} active TLCs, {} pending channel operations",
            activity.inflight_payments,
            activity.active_tlcs,
            activity.pending_channel_operations
        ))
    }
}

async fn try_stop_actor_if_idle_within(
    runtime_actor: FiberActorRef,
    timeout_ms: u64,
) -> Result<(), String> {
    ractor::call_t!(
        runtime_actor,
        |reply| FiberActorMessage::new_command(FiberActorCommand::TryStopHostedTenantIfIdle(reply)),
        timeout_ms
    )
    .map_err(|error| format!("failed to confirm hosted tenant idle before stop: {error}"))?
}

async fn wait_for_actor_stopped(actor: &FiberActorRef, timeout: std::time::Duration) -> bool {
    if actor.get_status() == ActorStatus::Stopped {
        return true;
    }
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if actor.get_status() == ActorStatus::Stopped {
            return true;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        tokio::time::sleep(remaining.min(std::time::Duration::from_millis(5))).await;
    }
}

impl HostedTenantRuntime {
    fn is_running(&self) -> bool {
        self.runtime_actor.get_status() < ActorStatus::Stopping
    }

    fn rpc_context(&self) -> Result<HostedTenantRpcContext, String> {
        self.rpc_context
            .clone()
            .ok_or_else(|| "hosted tenant runtime has no RPC context".to_string())
    }

    pub fn stop(self) {
        if let Some(public_network_actor) = self.public_network_actor {
            let _ = public_network_actor.send_message(NetworkActorMessage::new_command(
                FiberActorCommand::UnregisterInProcessPeer {
                    pubkey: self.tenant_pubkey,
                    generation: Some(self.generation),
                },
            ));
        }
        self.runtime_actor
            .stop(Some("hosted tenant runtime evicted".to_string()));
    }

    async fn stop_and_wait_bounded(self, timeout: std::time::Duration) -> Option<FiberActorRef> {
        if let Some(public_network_actor) = self.public_network_actor {
            let _ = public_network_actor.send_message(NetworkActorMessage::new_command(
                FiberActorCommand::UnregisterInProcessPeer {
                    pubkey: self.tenant_pubkey,
                    generation: Some(self.generation),
                },
            ));
        }
        let actor = self.runtime_actor;
        if actor.get_status() < ActorStatus::Stopping {
            actor.stop(Some("hosted tenant runtime evicted".to_string()));
        }
        if wait_for_actor_stopped(&actor, timeout).await {
            None
        } else {
            Some(actor)
        }
    }
}

/// Factory boundary used by the supervisor and by lightweight unit tests.
#[async_trait]
pub trait TenantRuntimeFactory: Send + Sync {
    fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String>;
    async fn start(
        &self,
        record: &HostedTenantRecord,
        generation: u64,
    ) -> Result<HostedTenantRuntime, String>;
    /// Optional hook allowing `LspService` to attach its actor reference once started
    /// so tenant runtime lifecycle events can trigger incremental per-tenant refreshes.
    fn set_lsp_service(&self, _lsp_service: ActorRef<super::LspServiceMessage>) {}
}

/// Starts a tenant-scoped Fiber channel/payment runtime and wires it to Public
/// T through the in-process transport.
pub struct FiberTenantRuntimeFactory<C = CkbRpcClient> {
    events: crate::signing::SigningEvents,
    lsp_config: LspConfig,
    template_config: FiberConfig,
    chain_client: C,
    chain_actor: ActorRef<CkbChainMessage>,
    public_network_actor: ActorRef<NetworkActorMessage>,
    tenant_store: Store,
    root_actor: ActorCell,
    default_shutdown_script: Script,
    #[cfg(feature = "watchtower")]
    lsp_service: OnceLock<ActorRef<super::LspServiceMessage>>,
}

impl<C: CkbChainClient + Clone + Send + Sync + 'static> FiberTenantRuntimeFactory<C> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        events: crate::signing::SigningEvents,
        lsp_config: LspConfig,
        template_config: FiberConfig,
        chain_client: C,
        chain_actor: ActorRef<CkbChainMessage>,
        public_network_actor: ActorRef<NetworkActorMessage>,
        tenant_store: Store,
        root_actor: ActorCell,
        default_shutdown_script: Script,
    ) -> Self {
        Self {
            events,
            lsp_config,
            template_config,
            chain_client,
            chain_actor,
            public_network_actor,
            tenant_store,
            root_actor,
            default_shutdown_script,
            #[cfg(feature = "watchtower")]
            lsp_service: OnceLock::new(),
        }
    }

    fn tenant_config(&self, tenant_id: &TenantId) -> FiberConfig {
        self.template_config
            .hosted_tenant_config(self.lsp_config.tenant_store_root().join(tenant_id.as_str()))
    }
}

#[async_trait]
impl<C: CkbChainClient + Clone + Send + Sync + 'static> TenantRuntimeFactory
    for FiberTenantRuntimeFactory<C>
{
    fn set_lsp_service(&self, lsp_service: ActorRef<super::LspServiceMessage>) {
        #[cfg(feature = "watchtower")]
        let _ = self.lsp_service.set(lsp_service);
        #[cfg(not(feature = "watchtower"))]
        let _ = lsp_service;
    }

    fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String> {
        let config = self.tenant_config(tenant_id);
        let tenant_pubkey = pubkey_from_tentacle(config.try_public_key().map_err(|error| {
            format!("failed to read or generate key for tenant {tenant_id}: {error}")
        })?);
        Ok(HostedTenantRecord {
            tenant_id: tenant_id.clone(),
            root_signer_pubkey: None,
            tenant_pubkey,
            created_at: crate::now_timestamp_as_millis_u64(),
            token_epoch: 0,
        })
    }

    async fn start(
        &self,
        record: &HostedTenantRecord,
        generation: u64,
    ) -> Result<HostedTenantRuntime, String> {
        let config = self.tenant_config(&record.tenant_id);
        let tenant_pubkey = pubkey_from_tentacle(config.try_public_key().map_err(|error| {
            format!(
                "failed to read key for tenant {}: {error}",
                record.tenant_id
            )
        })?);
        let tenant_features = config.gen_node_features();
        let public_node_id = pubkey_from_tentacle(
            self.template_config
                .try_public_key()
                .map_err(|error| format!("failed to read Public T key: {error}"))?,
        );
        let public_features = self.template_config.gen_node_features();
        if tenant_pubkey != record.tenant_pubkey {
            return Err(format!(
                "tenant {} key does not match its registered protocol key",
                record.tenant_id
            ));
        }

        let store = self
            .tenant_store
            .namespaced(NodeNamespace::hosted_tenant(record.tenant_id.as_str()));
        store.ensure_current_schema()?;
        let graph = Arc::new(RwLock::new(NetworkGraph::new_owned_channels(
            store.clone(),
            tenant_pubkey,
            public_node_id,
        )));
        let (event_sender, mut event_receiver) = mpsc::channel(1024);
        let actor = start_hosted_tenant_actor(
            self.events.channels(Some(record.tenant_id.to_string())),
            config.clone(),
            self.chain_client.clone(),
            self.chain_actor.clone(),
            event_sender,
            self.root_actor.clone(),
            store.clone(),
            None,
            graph,
            self.default_shutdown_script.clone(),
        )
        .await?;
        // Live updates while the tenant is running. Evict stops this loop but
        // must not remove the host watch row; PeriodicCheck keeps scanning it.
        // LspService also ensures the row exists on TenantChannelOnline.
        #[cfg(feature = "watchtower")]
        {
            let events = self.events.clone();
            let watchtower_store = self.tenant_store.clone();
            let tenant_node_id = super::tenant_watchtower_node_id(&tenant_pubkey);
            let watchtower_quotas = self.lsp_config.watchtower_quotas();
            let lsp_service = self.lsp_service.get().cloned();
            let tenant_id = record.tenant_id.clone();
            tokio::spawn(async move {
                while let Some(event) = event_receiver.recv().await {
                    let should_refresh_quota = matches!(
                        &event,
                        crate::NetworkServiceEvent::ChannelCreated(..)
                            | crate::NetworkServiceEvent::RemoteTxComplete(..)
                            | crate::NetworkServiceEvent::ChannelClosed(..)
                            | crate::NetworkServiceEvent::ChannelAbandon(..)
                            | crate::NetworkServiceEvent::ChannelFundingAborted(..)
                    );
                    crate::event_handler::forward_event_to_watchtower_store(
                        &events,
                        event,
                        &watchtower_store,
                        tenant_node_id.clone(),
                        &watchtower_quotas,
                    );
                    if should_refresh_quota {
                        if let Some(lsp_service) = &lsp_service {
                            let _ = lsp_service.send_message(
                                super::LspServiceMessage::RefreshTenantWatchtowerChannelQuota(
                                    tenant_id.clone(),
                                ),
                            );
                        }
                    }
                }
            });
        }
        #[cfg(not(feature = "watchtower"))]
        tokio::spawn(async move { while event_receiver.recv().await.is_some() {} });

        let mut runtime = HostedTenantRuntime {
            tenant_pubkey,
            generation,
            runtime_actor: actor.clone(),
            public_network_actor: None,
            rpc_context: None,
        };

        let activation_result = async {
            // Strict ordering:
            // 1. Register Public T on tenant so tenant can reply to Public T's ReestablishChannelV2.
            // 2. Register tenant (with generation) on Public T.
            // 3. Activate tenant on Public T so Public T's ChannelActors enqueue
            //    PeerReconnected(Some(generation)) before tenant activates.
            // 4. Activate Public T on tenant.
            ractor::call_t!(
                actor,
                |reply| FiberActorMessage::new_command(FiberActorCommand::RegisterInProcessPeer {
                    pubkey: public_node_id,
                    actor: FiberActorRef::from_network(&self.public_network_actor),
                    features: public_features,
                    generation: None,
                    reply,
                }),
                10_000
            )
            .map_err(|error| format!("failed to register Public T with tenant: {error}"))??;

            ractor::call_t!(
                self.public_network_actor,
                |reply| NetworkActorMessage::new_command(
                    FiberActorCommand::RegisterInProcessPeer {
                        pubkey: tenant_pubkey,
                        actor: actor.clone(),
                        features: tenant_features,
                        generation: Some(generation),
                        reply,
                    },
                ),
                10_000
            )
            .map_err(|error| format!("failed to register tenant with Public T: {error}"))??;

            ractor::call_t!(
                self.public_network_actor,
                |reply| NetworkActorMessage::new_command(FiberActorCommand::ActivateInProcessPeer(
                    tenant_pubkey,
                    reply,
                )),
                10_000
            )
            .map_err(|error| format!("failed to activate tenant with Public T: {error}"))??;

            ractor::call_t!(
                actor,
                |reply| FiberActorMessage::new_command(FiberActorCommand::ActivateInProcessPeer(
                    public_node_id,
                    reply,
                )),
                10_000
            )
            .map_err(|error| format!("failed to activate Public T with tenant: {error}"))??;
            Ok::<(), String>(())
        }
        .await;
        if let Err(error) = activation_result {
            let _ = self
                .public_network_actor
                .send_message(NetworkActorMessage::new_command(
                    FiberActorCommand::UnregisterInProcessPeer {
                        pubkey: tenant_pubkey,
                        generation: Some(generation),
                    },
                ));
            let _ = runtime.stop_and_wait_bounded(STOP_WAIT_TIMEOUT).await;
            return Err(error);
        }

        runtime.public_network_actor = Some(self.public_network_actor.clone());
        runtime.rpc_context = Some(HostedTenantRpcContext {
            tenant_id: record.tenant_id.clone(),
            config,
            fiber_actor: actor,
            public_node_id,
            store,
            runtime_lease: None,
        });
        Ok(runtime)
    }
}

/// Outcome of ensuring a tenant runtime is active, preserving any evicted
/// tenant IDs even when starting the requested tenant fails.
#[derive(Debug)]
pub struct EnsureTenantOutcome {
    /// Tenant IDs whose runtimes were evicted during this activation attempt.
    /// Callers must clean up evicted state (such as `ready_tenants` and watchtower
    /// caches) even when `result` is `Err`.
    pub evicted: Vec<TenantId>,
    /// Result of ensuring the requested tenant runtime is running.
    pub result: Result<(), String>,
}

struct ManagedTenantRuntime {
    runtime: HostedTenantRuntime,
    generation: u64,
    last_active_seq: u64,
    active_leases: Arc<AtomicUsize>,
}

impl ManagedTenantRuntime {
    fn active_lease_count(&self) -> usize {
        self.active_leases.load(Ordering::Acquire)
    }

    fn rpc_context(&self) -> Result<HostedTenantRpcContext, String> {
        let mut context = self.runtime.rpc_context()?;
        context.runtime_lease = Some(TenantRuntimeLease::acquire(Arc::clone(&self.active_leases)));
        Ok(context)
    }
}

/// Owns the bounded set of currently active tenant runtimes.
pub struct TenantSupervisor {
    factory: Arc<dyn TenantRuntimeFactory>,
    max_active_tenants: usize,
    runtimes: HashMap<TenantId, ManagedTenantRuntime>,
    stopping: HashMap<TenantId, FiberActorRef>,
    activity_seq: u64,
    next_generation: u64,
}

impl TenantSupervisor {
    pub fn new(factory: Arc<dyn TenantRuntimeFactory>, max_active_tenants: usize) -> Self {
        Self {
            factory,
            max_active_tenants,
            runtimes: HashMap::new(),
            stopping: HashMap::new(),
            activity_seq: 0,
            next_generation: 1,
        }
    }

    fn alloc_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation = self.next_generation.wrapping_add(1).max(1);
        generation
    }

    fn reap_stopped(&mut self) {
        self.stopping
            .retain(|_, actor| actor.get_status() != ActorStatus::Stopped);
    }

    async fn wait_for_prior_teardown(&mut self, tenant_id: &TenantId) -> Result<(), String> {
        self.reap_stopped();
        let Some(actor) = self.stopping.remove(tenant_id) else {
            return Ok(());
        };
        if wait_for_actor_stopped(&actor, STOP_WAIT_TIMEOUT).await {
            Ok(())
        } else {
            self.stopping.insert(tenant_id.clone(), actor);
            Err(format!("hosted tenant {tenant_id} is still stopping"))
        }
    }

    async fn try_evict_candidate(&mut self, candidate_id: &TenantId, timeout_ms: u64) -> bool {
        let Some(entry) = self.runtimes.get(candidate_id) else {
            return false;
        };
        if !entry.runtime.is_running() {
            if let Some(entry) = self.runtimes.remove(candidate_id) {
                if let Some(actor) = entry.runtime.stop_and_wait_bounded(STOP_WAIT_TIMEOUT).await {
                    self.stopping.insert(candidate_id.clone(), actor);
                }
                return true;
            }
            return false;
        }
        if entry.active_lease_count() > 0 {
            return false;
        }
        let actor = entry.runtime.runtime_actor.clone();
        if try_stop_actor_if_idle_within(actor, timeout_ms)
            .await
            .is_err()
        {
            return false;
        }
        if let Some(entry) = self.runtimes.remove(candidate_id) {
            if let Some(actor) = entry.runtime.stop_and_wait_bounded(STOP_WAIT_TIMEOUT).await {
                self.stopping.insert(candidate_id.clone(), actor);
            }
            true
        } else {
            false
        }
    }

    fn next_activity_seq(&mut self) -> u64 {
        self.activity_seq = self.activity_seq.wrapping_add(1);
        self.activity_seq
    }

    pub fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String> {
        self.factory.provision(tenant_id)
    }

    pub async fn ensure(&mut self, record: &HostedTenantRecord) -> Result<(), String> {
        self.ensure_evicting_idle(record, |_| true).await.result
    }

    /// Ensures `record` has an active runtime, bumping its LRU recency sequence.
    /// When `max_active_tenants` is reached, automatically evicts least-recently-used
    /// idle runtimes permitted by `can_evict` and returns all evicted tenant IDs
    /// alongside the activation result so callers can clean up evicted state even if
    /// starting `record` fails.
    pub async fn ensure_evicting_idle<F>(
        &mut self,
        record: &HostedTenantRecord,
        mut can_evict: F,
    ) -> EnsureTenantOutcome
    where
        F: FnMut(&TenantId) -> bool,
    {
        if self
            .runtimes
            .get(&record.tenant_id)
            .is_some_and(|entry| entry.runtime.is_running())
        {
            let seq = self.next_activity_seq();
            if let Some(entry) = self.runtimes.get_mut(&record.tenant_id) {
                entry.last_active_seq = seq;
            }
            return EnsureTenantOutcome {
                evicted: Vec::new(),
                result: Ok(()),
            };
        }
        let mut evicted = self.remove_stopped_runtimes();
        if self.max_active_tenants == 0 {
            return EnsureTenantOutcome {
                evicted,
                result: Err(format!(
                    "active tenant limit {} reached",
                    self.max_active_tenants
                )),
            };
        }
        if self.runtimes.len() >= self.max_active_tenants {
            let deadline = tokio::time::Instant::now() + DEFAULT_EVICTION_PASS_BUDGET;
            let mut candidates: Vec<(u64, TenantId)> = self
                .runtimes
                .iter()
                .map(|(tenant_id, entry)| (entry.last_active_seq, tenant_id.clone()))
                .collect();
            candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

            let mut probe_candidates: Vec<(TenantId, FiberActorRef)> = Vec::new();
            for (_, candidate_id) in candidates {
                if self.runtimes.len() < self.max_active_tenants {
                    break;
                }
                if !can_evict(&candidate_id) {
                    continue;
                }
                match self.runtimes.get(&candidate_id) {
                    Some(entry) if !entry.runtime.is_running() => {
                        if let Some(entry) = self.runtimes.remove(&candidate_id) {
                            let actor = entry.runtime.runtime_actor.clone();
                            entry.runtime.stop();
                            if actor.get_status() != ActorStatus::Stopped {
                                self.stopping.insert(candidate_id.clone(), actor);
                            }
                            evicted.push(candidate_id);
                        }
                    }
                    Some(entry) if entry.active_lease_count() > 0 => continue,
                    Some(entry) => {
                        probe_candidates.push((candidate_id, entry.runtime.runtime_actor.clone()));
                    }
                    None => continue,
                }
            }

            if self.runtimes.len() >= self.max_active_tenants && !probe_candidates.is_empty() {
                let timeout_ms = DEFAULT_EVICTION_PASS_BUDGET
                    .as_millis()
                    .clamp(1, IDLE_CHECK_TIMEOUT_MS as u128)
                    as u64;
                let mut probes = FuturesUnordered::new();
                for (idx, (_, actor)) in probe_candidates.iter().enumerate() {
                    let actor = actor.clone();
                    probes.push(async move {
                        let idle = is_actor_idle_within(actor, timeout_ms).await.is_ok();
                        (idx, idle)
                    });
                }

                let needed = self.runtimes.len() - self.max_active_tenants + 1;
                let mut resolved = vec![None; probe_candidates.len()];
                let _ = tokio::time::timeout_at(deadline, async {
                    while let Some((idx, is_idle)) = probes.next().await {
                        resolved[idx] = Some(is_idle);
                        // Stop probing early once we have `needed` confirmed-idle candidates
                        // with no unresolved older candidates ahead of them in LRU order.
                        let mut idle_prefix = 0usize;
                        for status in &resolved {
                            match status {
                                Some(true) => {
                                    idle_prefix += 1;
                                    if idle_prefix >= needed {
                                        return;
                                    }
                                }
                                Some(false) => {}
                                None => break,
                            }
                        }
                    }
                })
                .await;

                // Perform atomic check-and-stop OUTSIDE `timeout_at` so eviction confirmation
                // is never cancelled mid-await by the probe deadline, and candidates that became
                // busy during the wait are refused cleanly.
                for (idx, (candidate_id, _)) in probe_candidates.iter().enumerate() {
                    if self.runtimes.len() < self.max_active_tenants {
                        break;
                    }
                    if resolved[idx] == Some(true)
                        && self
                            .try_evict_candidate(
                                candidate_id,
                                DEFAULT_EVICTION_PASS_BUDGET.as_millis() as u64,
                            )
                            .await
                    {
                        evicted.push(candidate_id.clone());
                    }
                }
            }
        }
        if self.runtimes.len() >= self.max_active_tenants {
            return EnsureTenantOutcome {
                evicted,
                result: Err(format!(
                    "active tenant limit {} reached",
                    self.max_active_tenants
                )),
            };
        }
        if let Err(error) = self.wait_for_prior_teardown(&record.tenant_id).await {
            return EnsureTenantOutcome {
                evicted,
                result: Err(error),
            };
        }
        let generation = self.alloc_generation();
        let mut runtime = match self.factory.start(record, generation).await {
            Ok(runtime) => runtime,
            Err(error) => {
                return EnsureTenantOutcome {
                    evicted,
                    result: Err(error),
                };
            }
        };
        runtime.generation = generation;
        let seq = self.next_activity_seq();
        self.runtimes.insert(
            record.tenant_id.clone(),
            ManagedTenantRuntime {
                runtime,
                generation,
                last_active_seq: seq,
                active_leases: Arc::new(AtomicUsize::new(0)),
            },
        );
        EnsureTenantOutcome {
            evicted,
            result: Ok(()),
        }
    }

    pub async fn evict(&mut self, tenant_id: &TenantId) -> Result<bool, String> {
        let Some(entry) = self.runtimes.get(tenant_id) else {
            return Ok(false);
        };
        if entry.runtime.is_running() {
            let active_leases = entry.active_lease_count();
            if active_leases > 0 {
                return Err(format!(
                    "hosted tenant runtime is busy: {active_leases} active RPC lease(s)"
                ));
            }
            let actor = entry.runtime.runtime_actor.clone();
            try_stop_actor_if_idle_within(actor, IDLE_CHECK_TIMEOUT_MS).await?;
        }
        if let Some(entry) = self.runtimes.remove(tenant_id) {
            if let Some(actor) = entry.runtime.stop_and_wait_bounded(STOP_WAIT_TIMEOUT).await {
                self.stopping.insert(tenant_id.clone(), actor);
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn is_active(&self, tenant_id: &TenantId) -> bool {
        self.active_generation(tenant_id).is_some()
    }

    /// Returns the monotonic runtime generation of `tenant_id` if its runtime is currently active.
    pub fn active_generation(&self, tenant_id: &TenantId) -> Option<u64> {
        self.runtimes
            .get(tenant_id)
            .filter(|entry| entry.runtime.is_running())
            .map(|entry| entry.generation)
    }

    pub fn active_count(&self) -> usize {
        self.runtimes
            .values()
            .filter(|entry| entry.runtime.is_running())
            .count()
    }

    pub fn rpc_context(&self, tenant_id: &TenantId) -> Result<HostedTenantRpcContext, String> {
        let entry = self
            .runtimes
            .get(tenant_id)
            .filter(|entry| entry.runtime.is_running())
            .ok_or_else(|| format!("hosted tenant {tenant_id} runtime is not active"))?;
        entry.rpc_context()
    }

    fn remove_stopped_runtimes(&mut self) -> Vec<TenantId> {
        let stopped = self
            .runtimes
            .iter()
            .filter_map(|(tenant_id, entry)| {
                (!entry.runtime.is_running()).then_some(tenant_id.clone())
            })
            .collect::<Vec<_>>();
        for tenant_id in &stopped {
            if let Some(entry) = self.runtimes.remove(tenant_id) {
                let actor = entry.runtime.runtime_actor.clone();
                entry.runtime.stop();
                if actor.get_status() != ActorStatus::Stopped {
                    self.stopping.insert(tenant_id.clone(), actor);
                }
            }
        }
        stopped
    }
}

#[cfg(test)]
pub(crate) mod tests;
