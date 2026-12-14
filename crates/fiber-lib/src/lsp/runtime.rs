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

/// A running tenant-scoped Fiber runtime. It reuses the channel/payment
/// coordinator but has no listening P2P endpoint or gossip service.
pub struct HostedTenantRuntime {
    /// Local Fiber protocol identity. The runtime is not a public network node.
    pub tenant_pubkey: Pubkey,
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

impl HostedTenantRuntime {
    fn is_running(&self) -> bool {
        self.runtime_actor.get_status() < ActorStatus::Stopping
    }

    async fn ensure_idle(&self) -> Result<(), String> {
        is_actor_idle_within(self.runtime_actor.clone(), IDLE_CHECK_TIMEOUT_MS).await
    }

    fn rpc_context(&self) -> Result<HostedTenantRpcContext, String> {
        self.rpc_context
            .clone()
            .ok_or_else(|| "hosted tenant runtime has no RPC context".to_string())
    }

    pub fn stop(self) {
        if let Some(public_network_actor) = self.public_network_actor {
            let _ = public_network_actor.send_message(NetworkActorMessage::new_command(
                FiberActorCommand::UnregisterInProcessPeer(self.tenant_pubkey),
            ));
        }
        self.runtime_actor
            .stop(Some("hosted tenant runtime evicted".to_string()));
    }
}

/// Factory boundary used by the supervisor and by lightweight unit tests.
#[async_trait]
pub trait TenantRuntimeFactory: Send + Sync {
    fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String>;
    async fn start(&self, record: &HostedTenantRecord) -> Result<HostedTenantRuntime, String>;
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

    async fn start(&self, record: &HostedTenantRecord) -> Result<HostedTenantRuntime, String> {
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
            runtime_actor: actor.clone(),
            public_network_actor: None,
            rpc_context: None,
        };

        let activation_result = async {
            ractor::call_t!(
                actor,
                |reply| FiberActorMessage::new_command(FiberActorCommand::RegisterInProcessPeer {
                    pubkey: public_node_id,
                    actor: FiberActorRef::from_network(&self.public_network_actor),
                    features: public_features,
                    reply,
                },),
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
                        reply,
                    },
                ),
                10_000
            )
            .map_err(|error| format!("failed to register tenant with Public T: {error}"))??;

            ractor::call_t!(
                actor,
                |reply| FiberActorMessage::new_command(FiberActorCommand::ActivateInProcessPeer(
                    public_node_id,
                    reply,
                )),
                10_000
            )
            .map_err(|error| format!("failed to activate Public T with tenant: {error}"))??;

            ractor::call_t!(
                self.public_network_actor,
                |reply| NetworkActorMessage::new_command(FiberActorCommand::ActivateInProcessPeer(
                    tenant_pubkey,
                    reply,
                )),
                10_000
            )
            .map_err(|error| format!("failed to activate tenant with Public T: {error}"))??;
            Ok::<(), String>(())
        }
        .await;
        if let Err(error) = activation_result {
            let _ = self
                .public_network_actor
                .send_message(NetworkActorMessage::new_command(
                    FiberActorCommand::UnregisterInProcessPeer(tenant_pubkey),
                ));
            runtime.stop();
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
    pub evicted: Vec<TenantId>,
    pub result: Result<(), String>,
}

struct ManagedTenantRuntime {
    runtime: HostedTenantRuntime,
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
    activity_seq: u64,
}

impl TenantSupervisor {
    pub fn new(factory: Arc<dyn TenantRuntimeFactory>, max_active_tenants: usize) -> Self {
        Self {
            factory,
            max_active_tenants,
            runtimes: HashMap::new(),
            activity_seq: 0,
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
                            entry.runtime.stop();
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

                let mut resolved = vec![None; probe_candidates.len()];
                let mut next_lru_idx = 0usize;
                let _ = tokio::time::timeout_at(deadline, async {
                    while let Some((idx, is_idle)) = probes.next().await {
                        resolved[idx] = Some(is_idle);
                        while next_lru_idx < resolved.len() {
                            match resolved[next_lru_idx] {
                                Some(false) => next_lru_idx += 1,
                                Some(true) => {
                                    let candidate_id = &probe_candidates[next_lru_idx].0;
                                    if self
                                        .runtimes
                                        .get(candidate_id)
                                        .is_some_and(|entry| entry.active_lease_count() == 0)
                                    {
                                        if let Some(entry) = self.runtimes.remove(candidate_id) {
                                            entry.runtime.stop();
                                            evicted.push(candidate_id.clone());
                                        }
                                    }
                                    next_lru_idx += 1;
                                    if self.runtimes.len() < self.max_active_tenants {
                                        return;
                                    }
                                }
                                None => break,
                            }
                        }
                    }
                })
                .await;

                // If an older candidate timed out before replying, fall back to any later
                // candidate that already reported idle within the shared pass deadline.
                if self.runtimes.len() >= self.max_active_tenants {
                    for (idx, (candidate_id, _)) in
                        probe_candidates.iter().enumerate().skip(next_lru_idx)
                    {
                        if self.runtimes.len() < self.max_active_tenants {
                            break;
                        }
                        if resolved[idx] == Some(true)
                            && self
                                .runtimes
                                .get(candidate_id)
                                .is_some_and(|entry| entry.active_lease_count() == 0)
                        {
                            if let Some(entry) = self.runtimes.remove(candidate_id) {
                                entry.runtime.stop();
                                evicted.push(candidate_id.clone());
                            }
                        }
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
        let runtime = match self.factory.start(record).await {
            Ok(runtime) => runtime,
            Err(error) => {
                return EnsureTenantOutcome {
                    evicted,
                    result: Err(error),
                };
            }
        };
        let seq = self.next_activity_seq();
        self.runtimes.insert(
            record.tenant_id.clone(),
            ManagedTenantRuntime {
                runtime,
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
            entry.runtime.ensure_idle().await?;
            if let Some(entry) = self.runtimes.get(tenant_id) {
                let active_leases = entry.active_lease_count();
                if active_leases > 0 {
                    return Err(format!(
                        "hosted tenant runtime is busy: {active_leases} active RPC lease(s)"
                    ));
                }
            }
        }
        if let Some(entry) = self.runtimes.remove(tenant_id) {
            entry.runtime.stop();
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub fn is_active(&self, tenant_id: &TenantId) -> bool {
        self.runtimes
            .get(tenant_id)
            .is_some_and(|entry| entry.runtime.is_running())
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
                entry.runtime.stop();
            }
        }
        stopped
    }
}

#[cfg(test)]
pub(crate) mod tests;
