use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};

use ractor::{Actor, ActorRef};
use tokio::sync::{mpsc, oneshot, RwLock};

use crate::ckb::tests::test_utils::{MockChainState, MockCkbChainClient};
use crate::ckb::{CkbChainMessage, CkbConfig, SimulatedCkbActorBackend, SimulatedCkbChainActor};
use crate::fiber::gossip::{SimulatedGossipHandle, SimulatedGossipTransport};
use crate::fiber::graph::NetworkGraph;
use crate::fiber::peer_message_policy::PeerMessagePolicy;
use crate::fiber::types::BroadcastMessageWithTimestamp;
use crate::fiber::{FiberConfig, Privkey, Pubkey};
use crate::signing::SigningEvents;
use crate::simulation::SimulatedChainClientHook;
use crate::store::Store;

use super::{
    admit_inbound_fiber_message, FiberIngressPermit, InboundFiberAdmission, NetworkActor,
    NetworkActorMessage, NetworkActorStartArguments, NetworkServiceEvent,
};

/// Admission outcome from production [`PeerMessagePolicy`] on a simulated transport link.
#[derive(Debug)]
pub enum SimulatedPeerAdmission {
    /// Admitted with a live [`FiberIngressPermit`] holding global ingress budget.
    Admitted(FiberIngressPermit),
    /// Rate-limit or global ingress budget exceeded; disconnect peer.
    Disconnect,
    /// Repeated violation threshold reached or peer is currently banned; disconnect & reject reconnects.
    Ban,
}

/// Handle to a simulated node's production [`PeerMessagePolicy`].
#[derive(Clone, Debug)]
pub struct SimulatedPeerPolicy {
    policy: Arc<StdMutex<PeerMessagePolicy>>,
}

impl SimulatedPeerPolicy {
    /// Return whether `peer` is currently banned at the active simulation clock.
    pub fn is_banned(&self, peer: &Pubkey) -> bool {
        self.policy
            .lock()
            .expect("peer message policy lock")
            .is_banned(peer, crate::now_timestamp_as_millis_u64())
    }

    /// Admit an inbound frame of `bytes` from `peer` through production rate limits & ingress budget.
    pub fn admit(&self, peer: &Pubkey, bytes: u64) -> SimulatedPeerAdmission {
        match admit_inbound_fiber_message(
            &self.policy,
            peer,
            bytes,
            crate::now_timestamp_as_millis_u64(),
        ) {
            InboundFiberAdmission::Admitted(permit) => SimulatedPeerAdmission::Admitted(permit),
            InboundFiberAdmission::Disconnect => SimulatedPeerAdmission::Disconnect,
            InboundFiberAdmission::Ban => SimulatedPeerAdmission::Ban,
        }
    }

    /// Record an invalid frame (malformed/oversized) from `peer`; returns `true` if now banned.
    pub fn record_invalid(&self, peer: &Pubkey) -> bool {
        self.policy
            .lock()
            .expect("peer message policy lock")
            .record_invalid(peer, crate::now_timestamp_as_millis_u64())
    }

    /// Notify policy of peer disconnect so depleted buckets persist across reconnects.
    pub fn on_disconnected(&self, peer: &Pubkey) {
        self.policy
            .lock()
            .expect("peer message policy lock")
            .on_disconnected(peer, crate::now_timestamp_as_millis_u64());
    }
}

/// A Fiber data plane and its service events, owned by the current host runtime.
pub struct SimulatedNode {
    /// Commands and incoming peer messages use the regular Fiber mailbox.
    pub actor: ActorRef<NetworkActorMessage>,
    /// Resolves if the Fiber data plane exits.
    pub task: tokio::task::JoinHandle<()>,
    /// Service events emitted by the real channel, payment and network logic.
    pub events: mpsc::Receiver<NetworkServiceEvent>,
    /// Signed channel advertisements for delivery by the simulator.
    pub broadcasts: mpsc::UnboundedReceiver<Vec<BroadcastMessageWithTimestamp>>,
    /// The production `CkbChainActor` mailbox (backed by `SimulatedCkbActorBackend`)
    /// and supervisor of the real `CkbTxTracingActor`.
    pub chain_actor: ActorRef<CkbChainMessage>,
    /// Shared signing-event publisher wired into the node and optional LSP runtime.
    pub signing_events: SigningEvents,
    /// Shared mock CKB RPC client wired into the node and optional LSP runtime.
    pub chain_client: MockCkbChainClient,
    /// Shared production `PeerMessagePolicy` enforcing rate limits, bans, and ingress permits.
    pub peer_policy: SimulatedPeerPolicy,
    /// Live production `GossipActor` handle when wired to a simulated gossip transport.
    pub gossip: Option<SimulatedGossipHandle>,
    /// Shared production `NetworkGraph` for oracle auditing.
    pub network_graph: Arc<RwLock<NetworkGraph<Store>>>,
}

impl Drop for SimulatedNode {
    fn drop(&mut self) {
        fn unlink_children(parent: ractor::ActorCell) {
            for child in parent.get_children() {
                child.unlink(parent.clone());
                unlink_children(child);
            }
        }
        // Runtime cancellation skips Ractor's supervision cleanup.
        unlink_children(self.actor.get_cell());
        unlink_children(self.chain_actor.get_cell());
        if let Some(gossip) = &self.gossip {
            unlink_children(gossip.actor().get_cell());
        }
    }
}

/// Start a node with supplied identity, entropy, database and shared simulated chain.
/// Every node runs the real production `CkbChainActor` + `CkbTxTracingActor` backed by
/// the supplied [`SimulatedCkbActorBackend`].
/// The caller registers peers using the normal in-process connection commands.
#[allow(clippy::too_many_arguments)]
pub async fn start_node(
    config: FiberConfig,
    private_key: Privkey,
    entropy: [u8; 32],
    store: Store,
    chain_state: Arc<StdRwLock<MockChainState>>,
    actor_backend: Arc<dyn SimulatedCkbActorBackend>,
    client_hook: Arc<dyn SimulatedChainClientHook>,
    control: Arc<dyn super::P2pServiceControl>,
    gossip_transport: Option<Arc<dyn SimulatedGossipTransport>>,
) -> anyhow::Result<SimulatedNode> {
    anyhow::ensure!(
        crate::simulation::is_running(),
        "simulation environment missing"
    );
    let ckb_config = CkbConfig {
        tx_tracing_polling_interval_ms: 20,
        ..Default::default()
    };
    let (chain_actor, _) = Actor::spawn(
        None,
        SimulatedCkbChainActor::new(private_key.clone().into(), actor_backend),
        ckb_config,
    )
    .await?;
    let mut chain_client = MockCkbChainClient::new(chain_state);
    chain_client.simulation_hook = Some(client_hook);
    let network_graph = Arc::new(RwLock::new(NetworkGraph::new(
        store.clone(),
        private_key.pubkey(),
        true,
    )));
    let (sender, events) = mpsc::channel(512);
    let (broadcast, broadcasts) = mpsc::unbounded_channel();
    let (gossip_handle_tx, gossip_handle_rx) = oneshot::channel();
    let has_gossip = gossip_transport.is_some();
    let policy = Arc::new(StdMutex::new(PeerMessagePolicy::new(
        config.peer_message_policy,
    )));
    let signing_events = SigningEvents::default();
    let mut node = NetworkActor::new(
        sender,
        chain_actor.clone(),
        store,
        None,
        network_graph.clone(),
        chain_client.clone(),
    )
    .with_signing_events(signing_events.channels(None));
    node.core.simulation = Some(SimulatedTransport {
        key: private_key,
        entropy,
        broadcast,
        policy: policy.clone(),
        control,
        gossip_transport,
        gossip_handle_tx: StdMutex::new(Some(gossip_handle_tx)),
    });
    let (actor, task) = Actor::spawn(
        None,
        node,
        NetworkActorStartArguments {
            config,
            tracker: Default::default(),
            default_shutdown_script: Default::default(),
        },
    )
    .await?;
    let gossip = if has_gossip {
        gossip_handle_rx.await.ok()
    } else {
        None
    };
    Ok(SimulatedNode {
        actor,
        task,
        events,
        broadcasts,
        chain_actor,
        signing_events,
        chain_client,
        peer_policy: SimulatedPeerPolicy { policy },
        gossip,
        network_graph,
    })
}

pub(super) struct SimulatedTransport {
    pub key: Privkey,
    pub entropy: [u8; 32],
    pub broadcast: mpsc::UnboundedSender<Vec<BroadcastMessageWithTimestamp>>,
    pub policy: Arc<StdMutex<PeerMessagePolicy>>,
    pub control: Arc<dyn super::P2pServiceControl>,
    pub gossip_transport: Option<Arc<dyn SimulatedGossipTransport>>,
    pub gossip_handle_tx: StdMutex<Option<oneshot::Sender<SimulatedGossipHandle>>>,
}
