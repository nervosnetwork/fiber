use super::*;

use ractor::{Actor, ActorProcessingErr};
use tempfile::tempdir;

use crate::fiber::network::HostedTenantActivity;
use crate::fiber_types::Privkey;

impl HostedTenantRuntime {
    pub(crate) fn with_rpc_context(mut self, rpc_context: HostedTenantRpcContext) -> Self {
        self.rpc_context = Some(rpc_context);
        self
    }
}

impl HostedTenantRuntime {
    pub(crate) fn network_backed(
        tenant_pubkey: Pubkey,
        network_actor: ActorRef<NetworkActorMessage>,
    ) -> Self {
        Self {
            tenant_pubkey,
            runtime_actor: FiberActorRef::from_network(&network_actor),
            public_network_actor: None,
            rpc_context: None,
        }
    }
}

struct IdleTenantActor;

#[async_trait]
impl Actor for IdleTenantActor {
    type Msg = NetworkActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let NetworkActorMessage::Fiber(FiberActorMessage::Command(
            FiberActorCommand::GetHostedTenantActivity(reply),
        )) = message
        {
            let _ = reply.send(HostedTenantActivity::default());
        }
        Ok(())
    }
}

struct LeasedTestRuntimeFactory {
    store: Store,
    public_node_id: Pubkey,
}

#[async_trait]
impl TenantRuntimeFactory for LeasedTestRuntimeFactory {
    fn provision(&self, tenant_id: &TenantId) -> Result<HostedTenantRecord, String> {
        let mut seed = [0u8; 32];
        for (idx, byte) in tenant_id.as_str().bytes().enumerate() {
            seed[idx % 32] ^= byte.wrapping_add(1);
        }
        if seed == [0u8; 32] {
            seed[0] = 1;
        }
        Ok(HostedTenantRecord {
            tenant_id: tenant_id.clone(),
            root_signer_pubkey: None,
            tenant_pubkey: Privkey::from(&seed).pubkey(),
            created_at: 0,
            token_epoch: 0,
        })
    }

    async fn start(&self, record: &HostedTenantRecord) -> Result<HostedTenantRuntime, String> {
        let actor = Actor::spawn(None, IdleTenantActor, ())
            .await
            .map_err(|error| error.to_string())?
            .0;
        let tenant_store = self
            .store
            .namespaced(NodeNamespace::hosted_tenant(record.tenant_id.as_str()));
        let rpc_context = HostedTenantRpcContext {
            tenant_id: record.tenant_id.clone(),
            config: FiberConfig::default(),
            fiber_actor: FiberActorRef::from_network(&actor),
            public_node_id: self.public_node_id,
            store: tenant_store,
            runtime_lease: None,
        };
        Ok(
            HostedTenantRuntime::network_backed(record.tenant_pubkey, actor)
                .with_rpc_context(rpc_context),
        )
    }
}

#[tokio::test]
async fn tenant_supervisor_active_rpc_lease_blocks_eviction_until_dropped() {
    let dir = tempdir().expect("tempdir");
    let store = crate::store::open_store(dir.path()).expect("open store");
    let public_node_id = Privkey::from(&[7u8; 32]).pubkey();
    let factory = Arc::new(LeasedTestRuntimeFactory {
        store,
        public_node_id,
    });
    let mut supervisor = TenantSupervisor::new(factory.clone(), 1);
    let tenant_a = factory
        .provision(&TenantId::new("tenant-a").unwrap())
        .unwrap();
    let tenant_b = factory
        .provision(&TenantId::new("tenant-b").unwrap())
        .unwrap();

    supervisor.ensure(&tenant_a).await.unwrap();
    let rpc_context = supervisor.rpc_context(&tenant_a.tenant_id).unwrap();
    let cloned_context = rpc_context.clone();

    // Even though tenant A's actor reports idle (mid-RPC before sending an actor command),
    // tenant B arriving at capacity must not evict tenant A while any RpcContext lease is held.
    assert_eq!(
        supervisor.ensure(&tenant_b).await,
        Err("active tenant limit 1 reached".to_string())
    );
    assert!(supervisor.is_active(&tenant_a.tenant_id));
    assert!(!supervisor.is_active(&tenant_b.tenant_id));

    assert_eq!(
        supervisor.evict(&tenant_a.tenant_id).await.unwrap_err(),
        "hosted tenant runtime is busy: 2 active RPC lease(s)"
    );
    assert!(supervisor.is_active(&tenant_a.tenant_id));

    // Dropping one clone still leaves one active lease.
    drop(cloned_context);
    assert_eq!(
        supervisor.ensure(&tenant_b).await,
        Err("active tenant limit 1 reached".to_string())
    );
    assert_eq!(
        supervisor.evict(&tenant_a.tenant_id).await.unwrap_err(),
        "hosted tenant runtime is busy: 1 active RPC lease(s)"
    );

    // Tenant A's actor is still alive and accepts commands while the lease is held.
    let activity = ractor::call_t!(
        rpc_context.fiber_actor,
        |reply| FiberActorMessage::new_command(FiberActorCommand::GetHostedTenantActivity(reply)),
        5_000
    )
    .expect("tenant A actor should still be alive while leased");
    assert!(activity.is_idle());

    // Dropping the final RpcContext releases the lease; tenant B can now evict tenant A.
    drop(rpc_context);
    supervisor.ensure(&tenant_b).await.unwrap();
    assert!(!supervisor.is_active(&tenant_a.tenant_id));
    assert!(supervisor.is_active(&tenant_b.tenant_id));

    // Explicit eviction of an unleased idle tenant succeeds.
    assert!(supervisor.evict(&tenant_b.tenant_id).await.unwrap());
    assert!(!supervisor.is_active(&tenant_b.tenant_id));
}
