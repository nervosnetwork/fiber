#[cfg(feature = "watchtower")]
use std::sync::OnceLock;
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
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
        HostedTenantEvictionGate, NetworkActorMessage,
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
const PER_CANDIDATE_CONFIRM_TIMEOUT_MS: u64 = 250;
const STOP_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// A running tenant-scoped Fiber runtime. It reuses the channel/payment
/// coordinator but has no listening P2P endpoint or gossip service.
pub struct HostedTenantRuntime {
    /// Local Fiber protocol identity. The runtime is not a public network node.
    pub tenant_pubkey: Pubkey,
    runtime_actor: FiberActorRef,
    pub public_network_actor: Option<ActorRef<NetworkActorMessage>>,
    rpc_context: Option<HostedTenantRpcContext>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ProbeOutcome {
    Idle,
    Busy,
    Stopping,
}

async fn probe_actor_for_eviction(runtime_actor: FiberActorRef, timeout_ms: u64) -> ProbeOutcome {
    if runtime_actor.get_status() >= ActorStatus::Stopping {
        return ProbeOutcome::Stopping;
    }
    match ractor::call_t!(
        runtime_actor,
        |reply| FiberActorMessage::new_command(FiberActorCommand::GetHostedTenantActivity(reply)),
        timeout_ms
    ) {
        Ok(activity) if activity.is_idle() => ProbeOutcome::Idle,
        Ok(_) => ProbeOutcome::Busy,
        Err(error) => {
            if runtime_actor.get_status() >= ActorStatus::Stopping {
                return ProbeOutcome::Stopping;
            }
            if matches!(error, ractor::RactorErr::Messaging(_))
                && wait_for_actor_stopping(&runtime_actor, std::time::Duration::from_millis(50))
                    .await
            {
                // `ractor` drops the actor's message receiver (closing queued reply ports)
                // just before transitioning `ActorStatus` to `Stopping`.
                return ProbeOutcome::Stopping;
            }
            ProbeOutcome::Busy
        }
    }
}

struct CancelEvictionGateOnDrop(Arc<HostedTenantEvictionGate>);

impl Drop for CancelEvictionGateOnDrop {
    fn drop(&mut self) {
        let _ = self.0.try_cancel();
    }
}

async fn try_stop_actor_if_idle_within(
    runtime_actor: FiberActorRef,
    timeout_ms: u64,
) -> Result<(), String> {
    let gate = Arc::new(HostedTenantEvictionGate::new());
    let _cancel_on_drop = CancelEvictionGateOnDrop(Arc::clone(&gate));
    let actor_gate = Arc::clone(&gate);
    match ractor::call_t!(
        runtime_actor,
        |reply| FiberActorMessage::new_command(FiberActorCommand::TryStopHostedTenantIfIdle {
            gate: actor_gate,
            reply,
        }),
        timeout_ms
    ) {
        Ok(result) => result,
        Err(error) => {
            if !gate.try_cancel() {
                // Actor already won `ACCEPTED` at the timeout boundary and is stopping.
                return Ok(());
            }
            if runtime_actor.get_status() >= ActorStatus::Stopping {
                // Actor independently stopped/crashed before handling the eviction request.
                return Ok(());
            }
            if matches!(error, ractor::RactorErr::Messaging(_))
                && wait_for_actor_stopping(&runtime_actor, std::time::Duration::from_millis(50))
                    .await
            {
                // `ractor` drops the actor's message receiver (closing queued reply ports)
                // just before transitioning `ActorStatus` to `Stopping`.
                return Ok(());
            }
            Err(format!(
                "failed to confirm hosted tenant idle before stop: {error}"
            ))
        }
    }
}

async fn wait_for_actor_stopping(actor: &FiberActorRef, timeout: std::time::Duration) -> bool {
    if actor.get_status() >= ActorStatus::Stopping {
        return true;
    }
    tokio::task::yield_now().await;
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if actor.get_status() >= ActorStatus::Stopping {
            return true;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        tokio::time::sleep(remaining.min(std::time::Duration::from_millis(2))).await;
    }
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
                FiberActorCommand::UnregisterInProcessPeer(self.tenant_pubkey),
            ));
        }
        self.runtime_actor
            .stop(Some("hosted tenant runtime evicted".to_string()));
    }

    async fn stop_and_wait_bounded(self, timeout: std::time::Duration) -> Option<FiberActorRef> {
        if let Some(public_network_actor) = self.public_network_actor {
            let _ = public_network_actor.send_message(NetworkActorMessage::new_command(
                FiberActorCommand::UnregisterInProcessPeer(self.tenant_pubkey),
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
    async fn start(&self, record: &HostedTenantRecord) -> Result<HostedTenantRuntime, String>;
    /// Optional hook allowing `LspService` to attach its actor reference once started
    /// so tenant runtime lifecycle events can trigger incremental per-tenant refreshes.
    fn set_lsp_service(&self, _lsp_service: ActorRef<super::LspServiceMessage>) {}
    /// Optional hook allowing a factory to finish or reject prior failed-start teardown
    /// for `tenant_id` before `TenantSupervisor` evicts an unrelated active tenant.
    async fn wait_for_prior_teardown(&self, _tenant_id: &TenantId) -> Result<(), String> {
        Ok(())
    }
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
    stopping: Mutex<HashMap<TenantId, FiberActorRef>>,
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
            stopping: Mutex::new(HashMap::new()),
            #[cfg(feature = "watchtower")]
            lsp_service: OnceLock::new(),
        }
    }

    async fn wait_for_prior_failed_start_teardown(
        &self,
        tenant_id: &TenantId,
    ) -> Result<(), String> {
        let prior = {
            let mut stopping = self.stopping.lock().expect("stopping map lock");
            stopping.retain(|_, actor| actor.get_status() != ActorStatus::Stopped);
            stopping.get(tenant_id).cloned()
        };
        let Some(actor) = prior else {
            return Ok(());
        };
        if wait_for_actor_stopped(&actor, STOP_WAIT_TIMEOUT).await {
            let mut stopping = self.stopping.lock().expect("stopping map lock");
            if stopping
                .get(tenant_id)
                .is_some_and(|current| current.get_id() == actor.get_id())
            {
                stopping.remove(tenant_id);
            }
            Ok(())
        } else {
            Err(format!("hosted tenant {tenant_id} is still stopping"))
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

    async fn wait_for_prior_teardown(&self, tenant_id: &TenantId) -> Result<(), String> {
        self.wait_for_prior_failed_start_teardown(tenant_id).await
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
        self.wait_for_prior_failed_start_teardown(&record.tenant_id)
            .await?;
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
                    FiberActorCommand::UnregisterInProcessPeer(tenant_pubkey),
                ));
            if let Some(stopping_actor) = runtime.stop_and_wait_bounded(STOP_WAIT_TIMEOUT).await {
                self.stopping
                    .lock()
                    .expect("stopping map lock")
                    .insert(record.tenant_id.clone(), stopping_actor);
            }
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
}

impl TenantSupervisor {
    pub fn new(factory: Arc<dyn TenantRuntimeFactory>, max_active_tenants: usize) -> Self {
        Self {
            factory,
            max_active_tenants,
            runtimes: HashMap::new(),
            stopping: HashMap::new(),
            activity_seq: 0,
        }
    }

    fn reap_stopped(&mut self) {
        self.stopping
            .retain(|_, actor| actor.get_status() != ActorStatus::Stopped);
    }

    async fn wait_for_prior_teardown(&mut self, tenant_id: &TenantId) -> Result<(), String> {
        self.reap_stopped();
        if let Some(actor) = self.stopping.get(tenant_id).cloned() {
            if wait_for_actor_stopped(&actor, STOP_WAIT_TIMEOUT).await {
                if self
                    .stopping
                    .get(tenant_id)
                    .is_some_and(|current| current.get_id() == actor.get_id())
                {
                    self.stopping.remove(tenant_id);
                }
            } else {
                return Err(format!("hosted tenant {tenant_id} is still stopping"));
            }
        }
        self.factory.wait_for_prior_teardown(tenant_id).await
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
        // Wait for any prior teardown of the requested tenant (including one just moved from
        // `self.runtimes` into `self.stopping` above, or a failed start tracked by the factory)
        // BEFORE evicting an unrelated healthy tenant for capacity.
        if let Err(error) = self.wait_for_prior_teardown(&record.tenant_id).await {
            return EnsureTenantOutcome {
                evicted,
                result: Err(error),
            };
        }
        evicted.extend(self.remove_stopped_runtimes());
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
                    Some(_) if !can_evict(&candidate_id) => continue,
                    Some(entry) if entry.active_lease_count() > 0 => continue,
                    Some(entry) => {
                        probe_candidates.push((candidate_id, entry.runtime.runtime_actor.clone()));
                    }
                    None => continue,
                }
            }

            if self.runtimes.len() >= self.max_active_tenants && !probe_candidates.is_empty() {
                // Allow inner probe RPCs to survive across both the probe and stop phases;
                // outer `timeout_at(deadline, ...)` and `timeout_at(stop_deadline, ...)`
                // enforce the exact per-phase budgets.
                let probe_timeout_ms = (DEFAULT_EVICTION_PASS_BUDGET.as_millis() * 2)
                    .clamp(1, IDLE_CHECK_TIMEOUT_MS as u128)
                    as u64;
                let mut probes = FuturesUnordered::new();
                for (idx, (_, actor)) in probe_candidates.iter().enumerate() {
                    let actor = actor.clone();
                    probes.push(async move {
                        let outcome = probe_actor_for_eviction(actor, probe_timeout_ms).await;
                        (idx, outcome)
                    });
                }

                let needed = self.runtimes.len() - self.max_active_tenants + 1;
                let mut resolved = vec![None; probe_candidates.len()];
                let probe_completed_before_deadline = tokio::time::timeout_at(deadline, async {
                    while let Some((idx, outcome)) = probes.next().await {
                        resolved[idx] = Some(outcome);
                        // Dead/stopping candidates free capacity without violating LRU order.
                        let stopping_count = resolved
                            .iter()
                            .filter(|status| matches!(status, Some(ProbeOutcome::Stopping)))
                            .count();
                        // Stop probing early once dead candidates plus confirmed-idle oldest
                        // candidates (with no unresolved older candidates ahead of them) cover
                        // `needed`.
                        let mut idle_prefix = 0usize;
                        for status in &resolved {
                            match status {
                                Some(ProbeOutcome::Idle) => idle_prefix += 1,
                                Some(ProbeOutcome::Busy | ProbeOutcome::Stopping) => {}
                                None => break,
                            }
                        }
                        if stopping_count + idle_prefix >= needed {
                            return;
                        }
                    }
                })
                .await
                .is_ok();

                // Reap any candidate that stopped during probing BEFORE evicting healthy tenants.
                evicted.extend(self.remove_stopped_runtimes());

                // Perform atomic check-and-stop OUTSIDE `timeout_at` so eviction confirmation
                // is never cancelled mid-await by the probe deadline, and candidates that became
                // busy during the wait are refused cleanly. Share one bounded stop budget across
                // the loop so multiple stalled candidates cannot multiply `LspService` latency,
                // and cap per-candidate wait while other candidates remain so one stalled actor
                // cannot starve healthy idle fallbacks.
                let stop_deadline = tokio::time::Instant::now() + DEFAULT_EVICTION_PASS_BUDGET;
                let max_budget_ms = DEFAULT_EVICTION_PASS_BUDGET.as_millis() as u64;
                let mut attempted = vec![false; probe_candidates.len()];
                for (idx, (candidate_id, _)) in probe_candidates.iter().enumerate() {
                    evicted.extend(self.remove_stopped_runtimes());
                    if self.runtimes.len() < self.max_active_tenants {
                        break;
                    }
                    if resolved[idx] != Some(ProbeOutcome::Idle) {
                        continue;
                    }
                    let remaining =
                        stop_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    attempted[idx] = true;
                    let has_more_candidates = resolved[idx + 1..]
                        .iter()
                        .any(|status| matches!(status, Some(ProbeOutcome::Idle) | None));
                    let cap_ms = if has_more_candidates {
                        PER_CANDIDATE_CONFIRM_TIMEOUT_MS
                    } else {
                        max_budget_ms
                    };
                    let timeout_ms = remaining.as_millis().clamp(1, cap_ms as u128) as u64;
                    if self.try_evict_candidate(candidate_id, timeout_ms).await {
                        evicted.push(candidate_id.clone());
                    }
                }
                // If probing exited early on an idle prefix that subsequently became busy or
                // timed out, resume draining any remaining concurrent `probes` within the shared
                // stop budget so a hanging intermediate candidate cannot starve a later responsive
                // idle candidate. Skip resuming when probing already exhausted `deadline` so
                // already-hanging probes do not burn a second full budget.
                while probe_completed_before_deadline
                    && self.runtimes.len() >= self.max_active_tenants
                    && !probes.is_empty()
                {
                    evicted.extend(self.remove_stopped_runtimes());
                    if self.runtimes.len() < self.max_active_tenants {
                        break;
                    }
                    let remaining =
                        stop_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    match tokio::time::timeout_at(stop_deadline, probes.next()).await {
                        Ok(Some((idx, outcome))) => {
                            resolved[idx] = Some(outcome);
                            evicted.extend(self.remove_stopped_runtimes());
                            if self.runtimes.len() < self.max_active_tenants {
                                break;
                            }
                            if outcome == ProbeOutcome::Idle && !attempted[idx] {
                                attempted[idx] = true;
                                let remaining = stop_deadline
                                    .saturating_duration_since(tokio::time::Instant::now());
                                if remaining.is_zero() {
                                    break;
                                }
                                let cap_ms = if !probes.is_empty() {
                                    PER_CANDIDATE_CONFIRM_TIMEOUT_MS
                                } else {
                                    max_budget_ms
                                };
                                let timeout_ms =
                                    remaining.as_millis().clamp(1, cap_ms as u128) as u64;
                                let candidate_id = &probe_candidates[idx].0;
                                if self.try_evict_candidate(candidate_id, timeout_ms).await {
                                    evicted.push(candidate_id.clone());
                                }
                            }
                        }
                        Ok(None) | Err(_) => break,
                    }
                }
            }
        }
        evicted.extend(self.remove_stopped_runtimes());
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
