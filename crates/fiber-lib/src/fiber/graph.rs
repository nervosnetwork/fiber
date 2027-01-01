use super::channel::{ChannelActorState, ChannelActorStateStore};
use super::gossip::GossipMessageStore;
use super::history::{Direction, InternalResult, PaymentHistory, TimedResult};
use super::network::{get_chain_hash, BuildRouterCommand};
use super::path::NodeHeap;
use super::payment::SendPaymentDataExt;
use super::types::BroadcastMessageWithTimestamp;
use crate::fiber::channel::DEFAULT_FEE_RATE;
use crate::fiber::config::{
    DEFAULT_FINAL_TLC_EXPIRY_DELTA, DEFAULT_TLC_EXPIRY_DELTA, MAX_PAYMENT_TLC_EXPIRY_LIMIT,
    MIN_TLC_EXPIRY_DELTA,
};
use crate::fiber::fee::calculate_tlc_forward_fee;
use crate::fiber::history::SentNode;
use crate::fiber::key::KeyPair;
use crate::fiber::path::NodeHeapElement;
use crate::fiber::types::{TrampolineHopPayload, TrampolineOnionPacket};
use crate::fiber_types::PaymentSessionKey;
use crate::now_timestamp_as_millis_u64;
use crate::utils::arithmetic::{
    checked_add_u128, checked_add_u64, checked_f64_to_u128, checked_mul_u128, checked_sum_u128,
    ArithmeticError,
};
use ckb_types::packed::{OutPoint, Script};
use fiber_types::protocol::AnnouncedNodeName;
pub use fiber_types::ChannelUpdateInfo;
use fiber_types::{
    Attempt, BroadcastMessageID, ChannelAnnouncement, ChannelUpdate, Cursor, FeatureVector,
    Hash256, HopHint, NodeAnnouncement, PaymentHopData, PaymentSession, PaymentStatus,
    PersistedJit, PersistedJitOfflineHold, PersistedJitPeerRegistrations, Privkey, Pubkey,
    RouterHop, SendPaymentData, TlcErr, UdtCfgInfos,
};
use parking_lot::Mutex;
use rand::{rng, Rng};
use secp256k1::SECP256K1;
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use std::collections::{HashMap, HashSet};
#[cfg(all(test, not(target_arch = "wasm32")))]
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tentacle::{
    multiaddr::{MultiAddr, Protocol},
    secio::PeerId,
};
use thiserror::Error;
use tracing::log::error;
use tracing::{debug, info, trace, warn};
const DEFAULT_MIN_PROBABILITY: f64 = 0.01;
const PENDING_COUNT_PROBABILITY_DECAY: f64 = 0.95;
// Cap the pending-count decay exponent so distance penalty stays finite and within u128 bounds
// even for very high cumulative pending counts.
const MAX_PENDING_COUNT_PENALTY_EXPONENT: i32 = 500;
// Budget a short forwarding route for each remaining trampoline segment.
pub(crate) const TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT: u64 = 3;

#[cfg(all(test, not(target_arch = "wasm32")))]
static FIND_PATH_CALL_COUNT_FOR_TESTS: AtomicU64 = AtomicU64::new(0);

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn reset_find_path_call_count_for_tests() {
    FIND_PATH_CALL_COUNT_FOR_TESTS.store(0, Ordering::SeqCst);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(crate) fn find_path_call_count_for_tests() -> u64 {
    FIND_PATH_CALL_COUNT_FOR_TESTS.load(Ordering::SeqCst)
}

#[serde_as]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
/// Details about a node in the network, known from the network announcement.
pub struct NodeInfo {
    // The node's public key, which is used to identify the node in the network.
    pub node_id: Pubkey,
    // The node version
    pub version: String,
    // The timestamp set by the owner for the node announcement.
    pub timestamp: u64,
    // Tentatively using 64 bits for features. May change the type later while developing.
    // rust-lightning uses a Vec<u8> here.
    pub features: FeatureVector,
    // The name of the node. This is a human-readable string that is meant to be used for labelling nodes in the UI.
    pub node_name: AnnouncedNodeName,
    // All the reachable addresses.
    pub addresses: Vec<MultiAddr>,
    // If the other party funding more than this amount, we will automatically accept the channel.
    pub auto_accept_min_ckb_funding_amount: u64,
    // UDT config info
    pub udt_cfg_infos: UdtCfgInfos,
}

impl NodeInfo {
    pub fn cursor(&self) -> Cursor {
        Cursor::new(
            self.timestamp,
            BroadcastMessageID::NodeAnnouncement(self.node_id),
        )
    }
}

impl From<NodeAnnouncement> for NodeInfo {
    fn from(value: NodeAnnouncement) -> Self {
        Self {
            node_id: value.node_id,
            version: value.version,
            timestamp: value.timestamp,
            features: value.features,
            node_name: value.node_name,
            addresses: value.addresses,
            auto_accept_min_ckb_funding_amount: value.auto_accept_min_ckb_funding_amount,
            udt_cfg_infos: value.udt_cfg_infos,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChannelInfo {
    pub channel_outpoint: OutPoint,
    // The timestamp in the block header of the block that includes the funding transaction of the channel.
    pub timestamp: u64,

    pub features: u64,
    pub node1: Pubkey,
    pub node2: Pubkey,
    // The total capacity of the channel.
    pub capacity: u128,
    // UDT script
    pub udt_type_script: Option<Script>,
    pub update_of_node1: Option<ChannelUpdateInfo>,
    pub update_of_node2: Option<ChannelUpdateInfo>,
}

impl ChannelInfo {
    pub fn cursor(&self) -> Cursor {
        Cursor::new(
            self.timestamp,
            BroadcastMessageID::ChannelAnnouncement(self.channel_outpoint.clone()),
        )
    }

    pub fn out_point(&self) -> &OutPoint {
        &self.channel_outpoint
    }

    pub fn capacity(&self) -> u128 {
        self.capacity
    }

    pub fn node1(&self) -> Pubkey {
        self.node1
    }

    pub fn node2(&self) -> Pubkey {
        self.node2
    }

    pub fn udt_type_script(&self) -> &Option<Script> {
        &self.udt_type_script
    }

    pub fn channel_last_update_time(&self) -> Option<u64> {
        self.update_of_node2
            .as_ref()
            .map(|n| n.timestamp)
            .max(self.update_of_node1.as_ref().map(|n| n.timestamp))
    }

    pub fn get_send_node(&self, from: Pubkey) -> Option<SentNode> {
        if self.node1() == from {
            Some(SentNode::Node1)
        } else if self.node2() == from {
            Some(SentNode::Node2)
        } else {
            None
        }
    }

    /// Sender, receiver and the forwarding policy advertised by the sender.
    fn direction(&self, sender: SentNode) -> (Pubkey, Pubkey, Option<&ChannelUpdateInfo>) {
        match sender {
            SentNode::Node1 => (self.node1, self.node2, self.update_of_node1.as_ref()),
            SentNode::Node2 => (self.node2, self.node1, self.update_of_node2.as_ref()),
        }
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn get_channel_update_of(&self, node: Pubkey) -> Option<&ChannelUpdateInfo> {
        let (_, _, update) = self.direction(self.get_send_node(node)?);
        update
    }
}

impl TryFrom<&ChannelActorState> for ChannelInfo {
    type Error = String;

    fn try_from(state: &ChannelActorState) -> Result<Self, Self::Error> {
        if !state.is_ready() {
            return Err("Channel is not ready".to_string());
        }

        let Some(channel_outpoint) = state.get_funding_transaction_outpoint() else {
            return Err("Channel outpoint is not set".to_string());
        };

        let timestamp = state
            .funding_tx_confirmed_at
            .as_ref()
            .map(|(_, _, ts)| *ts)
            .unwrap_or_else(|| state.local_tlc_info.timestamp);
        let capacity = state
            .checked_liquid_capacity()
            .map_err(|err| err.to_string())?;
        let udt_type_script = state.funding_udt_type_script.clone();

        let (node1, node2, update_of_node1, update_of_node2) = if state.local_is_node1() {
            (
                state.local_pubkey,
                state.remote_pubkey,
                Some(state.get_local_channel_update_info()),
                state.get_remote_channel_update_info(),
            )
        } else {
            (
                state.remote_pubkey,
                state.local_pubkey,
                state.get_remote_channel_update_info(),
                Some(state.get_local_channel_update_info()),
            )
        };
        Ok(Self {
            channel_outpoint,
            timestamp,
            features: 0,
            node1,
            node2,
            capacity,
            udt_type_script,
            update_of_node1,
            update_of_node2,
        })
    }
}

impl From<(u64, ChannelAnnouncement)> for ChannelInfo {
    fn from((timestamp, channel_announcement): (u64, ChannelAnnouncement)) -> Self {
        Self {
            channel_outpoint: channel_announcement.channel_outpoint,
            timestamp,
            features: channel_announcement.features,
            node1: channel_announcement.node1_id,
            node2: channel_announcement.node2_id,
            capacity: channel_announcement.capacity,
            udt_type_script: channel_announcement.udt_type_script,
            update_of_node2: None,
            update_of_node1: None,
        }
    }
}

/// Update for our own channel has been made. We can use those events to update our graph.
/// The events only contain the information that is relevant for our own channels.
/// Other channel update events should be processed by gossip messages.
#[derive(Debug)]
pub enum OwnedChannelUpdateEvent {
    /// The channel is back online and can be used for routing payments.
    /// This normally means the peer is now reachable.
    Up(ChannelInfo),
    /// The channel is down and should not be used for routing payments.
    /// This normally means the peer is not reachable.
    Down(OutPoint),
    /// One direction of the channel is updated (e.g. new balance, new fee rate).
    Updated(OutPoint, Pubkey, ChannelUpdateInfo),
}

/// TODO: store this into DB in future?
#[derive(Clone, Debug, Default)]
pub struct ChannelStatElem {
    // The pending payment attempt for a channel,
    // increase when a payment is sent, decreasing when a payment is succeed or failed.
    pub pending_count: usize,
    // The total amount sent through the channel,
    // increase when a payment is sent, decreasing when a payment is only failed.
    pub node1_sent_amount: u128,
    pub node2_sent_amount: u128,
}

impl ChannelStatElem {
    pub fn new(pending_count: usize, sent_node: SentNode, amount: u128) -> Self {
        if sent_node == SentNode::Node1 {
            Self {
                pending_count,
                node1_sent_amount: amount,
                node2_sent_amount: 0,
            }
        } else {
            Self {
                pending_count,
                node1_sent_amount: 0,
                node2_sent_amount: amount,
            }
        }
    }

    pub fn new_attempt(&mut self, send_node: SentNode, amount: u128) {
        self.pending_count += 1;
        if send_node == SentNode::Node1 {
            self.node1_sent_amount = self.node1_sent_amount.saturating_add(amount);
        } else {
            self.node2_sent_amount = self.node2_sent_amount.saturating_add(amount);
        }
    }

    pub fn untrack_attempt(&mut self, send_node: SentNode, amount: u128) {
        self.pending_count = self.pending_count.saturating_sub(1);
        if send_node == SentNode::Node1 {
            self.node1_sent_amount = self.node1_sent_amount.saturating_sub(amount);
        } else {
            self.node2_sent_amount = self.node2_sent_amount.saturating_sub(amount);
        }
    }

    // when we cat channel update event from direct channel, the actual channel balance is more accurate
    // than the amount here, so we need to reset the sent amount to 0.
    pub fn reset_attempt(&mut self, sent_node: SentNode) {
        if sent_node == SentNode::Node1 {
            self.node1_sent_amount = 0;
        } else {
            self.node2_sent_amount = 0;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct GraphChannelStat {
    base: Option<Arc<Mutex<GraphChannelStat>>>,
    inner: HashMap<OutPoint, ChannelStatElem>,
    blocked: HashSet<OutPoint>,
    // Directed edges refused for this payment only, never part of liquidity history.
    pub(super) full_tlc_channels: HashSet<(Pubkey, OutPoint)>,
}

impl GraphChannelStat {
    pub fn new(base: Option<Arc<Mutex<GraphChannelStat>>>) -> Self {
        Self {
            base,
            ..Default::default()
        }
    }

    pub fn block_channel(&mut self, outpoint: OutPoint) {
        self.blocked.insert(outpoint);
    }

    pub fn blocks_channel(&self, outpoint: &OutPoint) -> bool {
        self.blocked.contains(outpoint)
    }

    fn slots_full(&self, from: Pubkey, channel: &OutPoint) -> bool {
        !self.full_tlc_channels.is_empty()
            && self.full_tlc_channels.contains(&(from, channel.clone()))
    }

    pub fn get_channel_count(&self, channel_outpoint: &OutPoint) -> usize {
        self.base
            .as_ref()
            .map_or(0, |base| base.lock().get_channel_count(channel_outpoint))
            .saturating_add(
                self.inner
                    .get(channel_outpoint)
                    .map_or(0, |stat| stat.pending_count),
            )
    }

    pub fn get_channel_sent_amount(
        &self,
        channel_outpoint: &OutPoint,
        sent_node: SentNode,
    ) -> u128 {
        self.base
            .as_ref()
            .map_or(0, |base| {
                base.lock()
                    .get_channel_sent_amount(channel_outpoint, sent_node)
            })
            .saturating_add(
                self.inner
                    .get(channel_outpoint)
                    .map(|stat| match sent_node {
                        SentNode::Node1 => stat.node1_sent_amount,
                        SentNode::Node2 => stat.node2_sent_amount,
                    })
                    .unwrap_or(0),
            )
    }

    pub fn add_channel(&mut self, channel_outpoint: &OutPoint, sent_node: SentNode, amount: u128) {
        self.inner
            .entry(channel_outpoint.clone())
            .and_modify(|e| e.new_attempt(sent_node, amount))
            .or_insert(ChannelStatElem::new(1, sent_node, amount));
    }

    pub fn remove_channel(&mut self, channel_outpoint: &OutPoint) {
        self.inner.remove(channel_outpoint);
    }

    pub fn reset_channel(&mut self, channel_outpoint: &OutPoint, sent_node: SentNode) {
        self.inner
            .entry(channel_outpoint.clone())
            .and_modify(|e| e.reset_attempt(sent_node));
    }

    pub fn untrack_channel(
        &mut self,
        channel_outpoint: &OutPoint,
        sent_node: SentNode,
        amount: u128,
    ) {
        self.inner
            .entry(channel_outpoint.clone())
            .and_modify(|e| e.untrack_attempt(sent_node, amount));
    }
}

/// A wrapper that combines `SendPaymentData` (the user's payment request) with
/// `GraphChannelStat` (runtime channel usage state for path-finding).
///
/// Graph methods accept `&SendPaymentState` instead of `&SendPaymentData`.
/// Thanks to `Deref<Target = SendPaymentData>`, all payment data fields
/// are accessible directly (e.g., `state.target_pubkey`), while the
/// runtime-only `channel_stats` field lives on this wrapper.
#[derive(Clone, Debug)]
pub struct SendPaymentState {
    /// The underlying payment request data.
    pub request: SendPaymentData,
    /// Runtime channel usage statistics for path-finding (overlay on global stats).
    pub channel_stats: GraphChannelStat,
    /// When false, a quoted JIT open fee is omitted from this route.
    pub charge_jit_open_fee: bool,
    /// When true and the invoice quotes `jit_open_fee == Some(0)`, attach a
    /// bounded routing fee for the liquidity node after a `FeeInsufficient` refusal.
    pub probe_jit_routing_fee: bool,
    /// When true, the bounded probe was refused. Give the liquidity node the
    /// fee cap that remains after the other trampoline hops.
    pub probe_jit_routing_fee_at_cap: bool,
}

impl SendPaymentState {
    /// Create a new `SendPaymentState` with default (empty) channel stats.
    pub fn new(request: SendPaymentData) -> Self {
        Self {
            request,
            channel_stats: Default::default(),
            charge_jit_open_fee: true,
            probe_jit_routing_fee: false,
            probe_jit_routing_fee_at_cap: false,
        }
    }

    /// Create a new `SendPaymentState` with specific channel stats.
    pub fn with_channel_stats(request: SendPaymentData, channel_stats: GraphChannelStat) -> Self {
        Self {
            request,
            channel_stats,
            charge_jit_open_fee: true,
            probe_jit_routing_fee: false,
            probe_jit_routing_fee_at_cap: false,
        }
    }
}

impl std::ops::Deref for SendPaymentState {
    type Target = SendPaymentData;

    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

impl From<SendPaymentData> for SendPaymentState {
    fn from(request: SendPaymentData) -> Self {
        Self::new(request)
    }
}

#[derive(Clone, Debug)]
pub struct NetworkGraph<S> {
    // Whether to always process gossip messages for our own channels.
    // See comments in should_process_gossip_message_for_channel for why we need this.
    // TLDR: Most of the tests do not need this. Only tests in src/fiber/tests/graph.rs need this.
    // We will only set this to true for tests in src/fiber/tests/graph.rs.
    #[cfg(any(test, feature = "bench"))]
    pub always_process_gossip_message: bool,
    // The pubkey of the node that is running this instance of the network graph.
    source: Pubkey,
    scope: NetworkGraphScope,
    // The public LSP that owns this hosted tenant runtime, independent of channel liveness.
    hosted_lsp: Option<Pubkey>,
    // All the channels in the network.
    pub(crate) channels: HashMap<OutPoint, ChannelInfo>,
    // Owned local channels currently known to be offline (at startup before reestablish,
    // or after `OwnedChannelUpdateEvent::Down`). Kept separately from `channels` so
    // `load_from_store()` reloading public gossip announcements cannot resurrect offline
    // local channels as routable, while leaving static-graph tests with no `FiberActor`
    // unaffected.
    offline_owned_channels: HashSet<OutPoint>,
    // Index: node_id -> set of channel outpoints involving this node
    // This accelerates queries like get_node_inbounds/get_channels_by_peer
    node_channels: HashMap<Pubkey, HashSet<OutPoint>>,
    // All the nodes in the network.
    nodes: HashMap<Pubkey, NodeInfo>,

    // Channel stats map, used to track the attempts for each channel,
    // this information is used to HELP the path finding algorithm for better routing in two ways:
    // 1. If a channel has more pending payment attempts, it may be overloaded and should not be used for routing.
    // 2. For middle hops, network graph can only get the channel capacity, track the balance of channel will be helpful
    channel_stats: Arc<Mutex<GraphChannelStat>>,

    // The latest cursor we read from the GossipMessageStore. When we need to refresh our view of the
    // the network, we need to load all the messages starting from this cursor.
    latest_cursor: Cursor,
    // A store is both a persistent storage from which we can fetch all the network messages.
    // and a state store where we can store our local state (e.g. when a node has been unresponsive
    // for a few rounds, we need to mark it as failed, this information needs to be persisted).
    // The formal use of the store is defined as a GossipMessageStore, while the latter is defined
    // as a NetworkGraphStateStore.
    store: S,
    pub(crate) history: PaymentHistory<S>,
    // Whether to process announcement of private address
    announce_private_addr: bool,

    #[cfg(test)]
    pub(crate) fixed_rand_expiry_delta: Option<u64>,

    #[cfg(any(feature = "metrics", test, feature = "bench"))]
    pub(crate) payment_find_path_stats: Arc<Mutex<HashMap<Hash256, u128>>>,
}

/// Selects which routing information a Fiber actor may retain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NetworkGraphScope {
    /// Public nodes load and process the shared gossip graph.
    Public,
    /// Hosted tenants retain only channel events owned by their Fiber actor.
    OwnedChannelsOnly,
}

#[derive(Error, Debug)]
pub enum PathFindError {
    #[error("Graph error: {0}")]
    Amount(String),
    #[error("PathFind error: no path found")]
    NoPathFound,
    #[error("Overflow error: {0}")]
    Overflow(String),
    #[error("Feature not enabled: {0}")]
    FeatureNotEnabled(String),
    #[error("Node not found in graph: {0}")]
    UnknownNode(String),
    #[error("Insufficient balance: {0}")]
    InsufficientBalance(String),
    #[error("Path find failed for min_tlc_value error: {0}")]
    TlcMinValue(u128),
    #[error("Graph other error: {0}")]
    Other(String),
}

impl From<ArithmeticError> for PathFindError {
    fn from(error: ArithmeticError) -> Self {
        Self::Overflow(error.to_string())
    }
}

#[derive(Debug)]
struct ResolvedRoute {
    hops: Vec<RouterHop>,
    amount: u128,
    trampoline_onion: Option<Vec<u8>>,
    final_hop_expiry_delta_override: Option<u64>,
    used_jit_fee_cap: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum JitIntermediateFeePolicy {
    PreferGenerousOrScale,
    RequireGenerous,
    BalancedShare,
}

const MAX_JIT_FEE_SEARCH_STEPS: usize = u128::BITS as usize;

/// Routing fee for one trampoline hop when the open fee is not being charged.
pub(crate) fn jit_probe_hop_fee(final_amount: u128) -> Result<u128, PathFindError> {
    let one_hop_fee = calculate_tlc_forward_fee(final_amount, DEFAULT_FEE_RATE as u128)
        .map_err(|err| PathFindError::Other(format!("invalid JIT probe fee: {err}")))?;
    Ok(checked_mul_u128(
        one_hop_fee.max(1),
        10,
        "JIT probe hop fee",
    )?)
}

struct TrampolineRouteParts<'a> {
    hops: &'a [Pubkey],
    fees: &'a [u128],
    route_to_trampoline: Vec<RouterHop>,
    resolved_amount: u128,
    final_amount: u128,
    payment_data: &'a SendPaymentState,
    route_tlc_expiry_limit: u64,
    final_hop_expiry_delta: u64,
}

struct PlannedJitRoute {
    fees: Vec<u128>,
    route_to_trampoline: Vec<RouterHop>,
    delivered: u128,
    route_tlc_expiry_limit: u64,
    trampoline_forward_expiry_delta: u64,
}

fn choose_jit_trampoline_fees(
    generous: Vec<u128>,
    minimal: Vec<u128>,
    routing_budget: u128,
    open_fee: u128,
    max_fee_amount: u128,
) -> Result<(Vec<u128>, u128), PathFindError> {
    let last = generous.len() - 1;
    let generous_routing = checked_sum_u128(
        generous[..last].iter().copied(),
        "JIT trampoline routing fees",
    )?;
    if generous_routing <= routing_budget {
        return Ok((generous, generous_routing));
    }
    let minimal_routing = checked_sum_u128(
        minimal[..last].iter().copied(),
        "JIT trampoline routing fees",
    )?;
    if minimal_routing <= routing_budget {
        return Ok((minimal, minimal_routing));
    }
    Err(PathFindError::Other(format!(
        "max_fee_amount is too low for the route to the JIT liquidity node: open fee {open_fee}, trampoline routing {minimal_routing}, fee cap {max_fee_amount}"
    )))
}

impl<S> NetworkGraph<S>
where
    S: NetworkGraphStateStore
        + ChannelActorStateStore
        + GossipMessageStore
        + Clone
        + Send
        + Sync
        + 'static,
{
    pub fn new(store: S, source: Pubkey, announce_private_addr: bool) -> Self {
        let mut network_graph = Self::empty(
            store,
            source,
            announce_private_addr,
            NetworkGraphScope::Public,
        );
        network_graph.load_from_store();
        network_graph
    }

    /// Build a graph view for a local-only hosted tenant.
    ///
    /// The view starts empty and is populated only by owned-channel events. It
    /// deliberately does not load public gossip from the shared physical store;
    /// the tenant only needs its private first-hop channel to the public LSP
    /// node when constructing a trampoline payment.
    #[cfg(all(not(target_arch = "wasm32"), feature = "lsp"))]
    pub(crate) fn new_owned_channels(store: S, source: Pubkey, hosted_lsp: Pubkey) -> Self {
        let mut graph = Self::empty(store, source, false, NetworkGraphScope::OwnedChannelsOnly);
        graph.hosted_lsp = Some(hosted_lsp);
        graph
    }

    fn empty(
        store: S,
        source: Pubkey,
        announce_private_addr: bool,
        scope: NetworkGraphScope,
    ) -> Self {
        Self {
            #[cfg(any(test, feature = "bench"))]
            always_process_gossip_message: false,
            source,
            scope,
            hosted_lsp: None,
            channels: HashMap::new(),
            offline_owned_channels: HashSet::new(),
            node_channels: HashMap::new(),
            channel_stats: Default::default(),
            nodes: HashMap::new(),
            latest_cursor: Cursor::default(),
            store: store.clone(),
            history: PaymentHistory::new(source, None, store),
            announce_private_addr,
            #[cfg(test)]
            fixed_rand_expiry_delta: None,
            #[cfg(any(feature = "metrics", test, feature = "bench"))]
            payment_find_path_stats: Default::default(),
        }
    }

    pub fn get_latest_cursor(&self) -> &Cursor {
        &self.latest_cursor
    }

    fn update_latest_cursor(&mut self, cursor: Cursor) {
        if cursor > self.latest_cursor {
            self.latest_cursor = cursor;
        }
    }

    pub(crate) fn channel_stats(&self) -> Arc<Mutex<GraphChannelStat>> {
        self.channel_stats.clone()
    }

    pub(crate) fn reset_channel_stats_for_direct_channel(
        &mut self,
        channel_outpoint: &OutPoint,
        node: Pubkey,
    ) {
        if let Some(sent_node) = self.get_channel_sent_node(channel_outpoint, node) {
            self.channel_stats
                .lock()
                .reset_channel(channel_outpoint, sent_node);
        }
    }

    // Update the network graph with the messages received from the network.
    // Returns true if the network graph has been updated.
    pub(crate) fn update_for_messages(
        &mut self,
        messages: Vec<BroadcastMessageWithTimestamp>,
    ) -> bool {
        if self.scope == NetworkGraphScope::OwnedChannelsOnly {
            return false;
        }
        if messages.is_empty() {
            return false;
        }
        for message in messages {
            if message.chain_hash() != get_chain_hash() {
                warn!(
                    "Chain hash mismatch: having {:?}, expecting {:?}, full message {:?}",
                    message.chain_hash(),
                    get_chain_hash(),
                    &message
                );
                continue;
            }
            self.update_latest_cursor(message.cursor());
            match message {
                BroadcastMessageWithTimestamp::ChannelAnnouncement(
                    timestamp,
                    channel_announcement,
                ) => {
                    self.process_channel_announcement(timestamp, channel_announcement);
                }
                BroadcastMessageWithTimestamp::ChannelUpdate(channel_update) => {
                    debug!("process channel update: {:?}", &channel_update);
                    self.process_channel_update(channel_update);
                }
                BroadcastMessageWithTimestamp::NodeAnnouncement(node_announcement) => {
                    self.process_node_announcement(node_announcement);
                }
            }
        }
        return true;
    }

    // Process the events that are relevant for our own channels, and update the graph accordingly.
    pub(crate) fn mark_owned_channel_offline(&mut self, channel_outpoint: OutPoint) {
        self.offline_owned_channels.insert(channel_outpoint);
    }

    pub(crate) fn process_owned_channel_update_event(&mut self, event: OwnedChannelUpdateEvent) {
        match event {
            OwnedChannelUpdateEvent::Up(channel_info) => {
                self.offline_owned_channels
                    .remove(&channel_info.channel_outpoint);
                // Normally the channel_info passed here is the latest channel info,
                // so we can just overwrite the old channel info.
                self.history
                    .remove_channel_history(&channel_info.channel_outpoint);
                // Update node_channels index
                self.node_channels
                    .entry(channel_info.node1())
                    .or_default()
                    .insert(channel_info.channel_outpoint.clone());
                self.node_channels
                    .entry(channel_info.node2())
                    .or_default()
                    .insert(channel_info.channel_outpoint.clone());
                self.channels
                    .insert(channel_info.channel_outpoint.clone(), channel_info);
            }
            OwnedChannelUpdateEvent::Down(channel_outpoint) => {
                self.offline_owned_channels.insert(channel_outpoint.clone());
                // Remove from node_channels index
                if let Some(channel) = self.channels.get(&channel_outpoint) {
                    if let Some(set) = self.node_channels.get_mut(&channel.node1()) {
                        set.remove(&channel_outpoint);
                        if set.is_empty() {
                            self.node_channels.remove(&channel.node1());
                        }
                    }
                    if let Some(set) = self.node_channels.get_mut(&channel.node2()) {
                        set.remove(&channel_outpoint);
                        if set.is_empty() {
                            self.node_channels.remove(&channel.node2());
                        }
                    }
                }
                self.channels.remove(&channel_outpoint);
                self.channel_stats.lock().remove_channel(&channel_outpoint);
            }
            OwnedChannelUpdateEvent::Updated(channel_outpoint, node, channel_update) => {
                if let Some(channel) = self.channels.get_mut(&channel_outpoint) {
                    if node == channel.node2() {
                        channel.update_of_node2 = Some(channel_update);
                    }
                    if node == channel.node1() {
                        channel.update_of_node1 = Some(channel_update);
                    }
                }
                self.reset_channel_stats_for_direct_channel(&channel_outpoint, node);
            }
        }
    }

    // Load all the broadcast messages starting from latest_cursor from the store.
    // Process them and set nodes and channels accordingly.
    pub(crate) fn load_from_store(&mut self) {
        loop {
            let messages = self.store.get_broadcast_messages(&self.latest_cursor, 0);
            if messages.is_empty() {
                break;
            }
            self.update_for_messages(messages);
        }
    }

    // Completely reload from store. Because messages with larger timestamp
    // can be added to the store earlier than messages with smaller timestamp,
    // It is possible in regular load_from_store may skip some messages.
    // We use this method to reset the cursor and load all messages from start.
    #[cfg(any(test, feature = "bench"))]
    pub fn reload_from_store(&mut self) {
        self.reset();
        self.load_from_store();
    }

    #[cfg(any(test, feature = "bench"))]
    pub(crate) fn clear_history(&mut self) {
        self.history.reset();
    }

    fn validated_channel_update_info(channel_update: &ChannelUpdate) -> Option<ChannelUpdateInfo> {
        // the channel_update RPC has already checked the tlc_expiry_delta is in the range
        // but a malicious node may send a channel update with a too large expiry delta
        // which makes the network graph contains a channel update with a too large expiry delta.
        // We need to check it again here to avoid any malicious channel update
        // Note: we don't check the tlc_expiry_delta is too small here, because it does not effect
        // the path finding, and a too small tlc_expiry_delta only makes the hop itself more risky.
        if channel_update.tlc_expiry_delta > MAX_PAYMENT_TLC_EXPIRY_LIMIT {
            error!(
                "Channel update has too large expiry delta: {} > {}, channel update: {:?}",
                channel_update.tlc_expiry_delta, MAX_PAYMENT_TLC_EXPIRY_LIMIT, &channel_update
            );
            return None;
        }
        if channel_update.tlc_fee_proportional_millionths > u64::MAX as u128 {
            error!(
                "Channel update has too large fee rate: {} > {}, channel update: {:?}",
                channel_update.tlc_fee_proportional_millionths,
                u64::MAX,
                &channel_update
            );
            return None;
        }
        Some(ChannelUpdateInfo::from(channel_update))
    }

    fn load_channel_updates_from_store(&self, channel_info: &mut ChannelInfo) {
        let channel_update_of_node1 = self
            .store
            .get_latest_channel_update(&channel_info.channel_outpoint, true)
            .as_ref()
            .and_then(Self::validated_channel_update_info);
        let channel_update_of_node2 = self
            .store
            .get_latest_channel_update(&channel_info.channel_outpoint, false)
            .as_ref()
            .and_then(Self::validated_channel_update_info);
        channel_info.update_of_node1 = channel_update_of_node1;
        channel_info.update_of_node2 = channel_update_of_node2;
    }

    fn load_channel_info_mut(&mut self, channel_outpoint: &OutPoint) -> Option<&mut ChannelInfo> {
        if !self.channels.contains_key(channel_outpoint) {
            if let Some((timestamp, channel_announcement)) =
                self.store.get_latest_channel_announcement(channel_outpoint)
            {
                self.process_channel_announcement(timestamp, channel_announcement);
            }
        }
        self.channels.get_mut(channel_outpoint)
    }

    // We don't need to process our own channel announcement with gossip messages.
    // They are processed by passing OwnedChannelUpdateEvents to the graph.
    // These are real-time events with more detailed information (e.g. balance).
    // We don't want to overwrite their detailed information here.
    // But tests in src/fiber/tests/graph.rs need to process gossip messages
    // to update the network graph. Many of the tests are messages from the graph.source.
    // If we ignore these messages, the graph won't be updated. And many tests will fail.
    fn should_process_gossip_message_for_nodes(&self, node1: &Pubkey, node2: &Pubkey) -> bool {
        #[cfg(any(test, feature = "bench"))]
        if self.always_process_gossip_message {
            return true;
        }
        !(&self.source == node1 || &self.source == node2)
    }

    fn process_channel_announcement(
        &mut self,
        timestamp: u64,
        channel_announcement: ChannelAnnouncement,
    ) -> Option<Cursor> {
        if !self.should_process_gossip_message_for_nodes(
            &channel_announcement.node1_id,
            &channel_announcement.node2_id,
        ) {
            return None;
        }

        match self.channels.get(&channel_announcement.channel_outpoint) {
            Some(_channel) => {
                trace!(
                    "Channel already exists, ignoring: {:?}",
                    &channel_announcement
                );
                return None;
            }
            None => {
                let cursor = Cursor::new(
                    timestamp,
                    BroadcastMessageID::ChannelAnnouncement(
                        channel_announcement.channel_outpoint.clone(),
                    ),
                );
                trace!(
                    "Inserting new channel announcement: {:?}",
                    &channel_announcement
                );
                let channel_info = ChannelInfo::from((timestamp, channel_announcement));
                // The history needs to know the mapping between nodes and channels.
                // So that when a node is marked as failed, the history can mark all the channels
                // associated with the node as failed. Here we tell the history about
                // the mapping between nodes and channels.
                self.history
                    .add_node_channel_map(channel_info.node1, channel_info.out_point().clone());
                self.history
                    .add_node_channel_map(channel_info.node2, channel_info.out_point().clone());
                // Update node_channels index
                self.node_channels
                    .entry(channel_info.node1)
                    .or_default()
                    .insert(channel_info.channel_outpoint.clone());
                self.node_channels
                    .entry(channel_info.node2)
                    .or_default()
                    .insert(channel_info.channel_outpoint.clone());
                self.channels
                    .insert(channel_info.channel_outpoint.clone(), channel_info);
                return Some(cursor);
            }
        }
    }

    fn process_channel_update(&mut self, channel_update: ChannelUpdate) -> Option<Cursor> {
        let channel_update_info = Self::validated_channel_update_info(&channel_update)?;
        match self.get_channel(&channel_update.channel_outpoint) {
            Some(channel)
                if !self
                    .should_process_gossip_message_for_nodes(&channel.node1, &channel.node2) =>
            {
                return None;
            }
            _ => {}
        }
        let channel = self.load_channel_info_mut(&channel_update.channel_outpoint)?;
        let update_info = if channel_update.is_update_of_node_1() {
            &mut channel.update_of_node1
        } else {
            &mut channel.update_of_node2
        };

        match update_info {
            Some(old_update) if old_update.timestamp >= channel_update.timestamp => {
                trace!(
                    "Ignoring outdated channel update {:?} for channel {:?}",
                    &channel_update,
                    &channel
                );
                return None;
            }
            _ => {
                let cursor = Cursor::new(
                    channel_update.timestamp,
                    BroadcastMessageID::ChannelUpdate(channel_update.channel_outpoint.clone()),
                );
                trace!(
                    "Saving new channel update to the graph: {:?}",
                    &channel_update
                );
                *update_info = Some(channel_update_info);
                self.history.process_channel_update(&channel_update);
                return Some(cursor);
            }
        }
    }

    pub(crate) fn process_node_announcement(
        &mut self,
        mut node_announcement: NodeAnnouncement,
    ) -> Option<Cursor> {
        debug!("Processing node announcement: {:?}", &node_announcement);

        let expected_peer_id =
            PeerId::from_public_key(&super::types::pubkey_to_tentacle(node_announcement.node_id));
        node_announcement.addresses.retain(|addr| {
            addr.iter().all(|proto| {
                if let Protocol::P2P(ref peer_id_bytes) = proto {
                    return peer_id_bytes.as_ref() == expected_peer_id.as_bytes();
                }
                true
            })
        });

        if !self.announce_private_addr {
            node_announcement
                .addresses
                .retain(crate::utils::is_addr_reachable);

            if node_announcement.addresses.is_empty() {
                return None;
            }
        }
        let node_info = NodeInfo::from(node_announcement);
        match self.nodes.get(&node_info.node_id) {
            Some(old_node) if old_node.timestamp >= node_info.timestamp => {
                trace!(
                    "Ignoring outdated node announcement {:?} for node {:?}",
                    &node_info,
                    &old_node
                );
                return None;
            }
            _ => {
                let cursor = Cursor::new(
                    node_info.timestamp,
                    BroadcastMessageID::NodeAnnouncement(node_info.node_id),
                );
                trace!("Saving new node info to the graph: {:?}", &node_info);
                self.nodes.insert(node_info.node_id, node_info);
                return Some(cursor);
            }
        }
    }

    pub(crate) fn num_of_nodes(&self) -> usize {
        self.nodes.len()
    }

    pub(crate) fn sample_n_peers_to_connect(&self, n: usize) -> HashMap<Pubkey, Vec<MultiAddr>> {
        // TODO: we may need to shuffle the nodes before selecting the first n nodes,
        // to avoid some malicious nodes from being always selected.
        self.nodes
            .iter()
            .filter(|(k, _)| **k != self.source)
            .take(n)
            .map(|(k, v)| (*k, v.addresses.clone()))
            .collect()
    }

    pub fn nodes(&self) -> impl Iterator<Item = &NodeInfo> {
        self.nodes.values()
    }

    pub fn get_nodes_with_params(&self, limit: usize, after: Option<Cursor>) -> Vec<NodeInfo> {
        let mut cursor = after.unwrap_or_default();
        let mut result = Vec::new();
        loop {
            let batch = self
                .store
                .get_broadcast_messages(&cursor, if limit > 0 { limit - result.len() } else { 0 });
            if batch.is_empty() {
                break;
            }
            for message in batch {
                cursor = message.cursor();
                if let BroadcastMessageWithTimestamp::NodeAnnouncement(node_announcement) = message
                {
                    result.push(NodeInfo::from(node_announcement));
                    if limit > 0 && result.len() >= limit {
                        return result;
                    }
                }
            }
        }
        result
    }

    pub fn get_node(&self, node_id: &Pubkey) -> Option<&NodeInfo> {
        self.nodes.get(node_id)
    }

    pub fn channels(&self) -> impl Iterator<Item = &ChannelInfo> {
        self.channels.values()
    }

    pub fn get_channel(&self, outpoint: &OutPoint) -> Option<&ChannelInfo> {
        self.channels.get(outpoint)
    }

    pub fn get_channel_sent_node(&self, outpoint: &OutPoint, from: Pubkey) -> Option<SentNode> {
        self.get_channel(outpoint)?.get_send_node(from)
    }

    pub(crate) fn get_outbound_channel_info_and_update(
        &self,
        outpoint: &OutPoint,
        from: Pubkey,
    ) -> (Option<&ChannelInfo>, Option<&ChannelUpdateInfo>) {
        if let Some(channel) = self.get_channel(outpoint) {
            if let Some(sender) = channel.get_send_node(from) {
                let (_, _, update) = channel.direction(sender);
                return (Some(channel), update);
            }
        }
        (None, None)
    }

    pub fn get_channels_with_params(
        &self,
        limit: usize,
        after: Option<Cursor>,
    ) -> Vec<ChannelInfo> {
        let mut cursor = after.unwrap_or_default();
        let mut result = Vec::new();
        loop {
            let batch = self
                .store
                .get_broadcast_messages(&cursor, if limit > 0 { limit - result.len() } else { 0 });
            if batch.is_empty() {
                break;
            }
            for message in batch {
                cursor = message.cursor();
                if let BroadcastMessageWithTimestamp::ChannelAnnouncement(
                    timestamp,
                    channel_announcement,
                ) = message
                {
                    let mut channel_info = ChannelInfo::from((timestamp, channel_announcement));
                    self.load_channel_updates_from_store(&mut channel_info);
                    let is_closed = channel_info.update_of_node1.is_some_and(|u| !u.enabled)
                        && channel_info.update_of_node2.is_some_and(|u| !u.enabled);
                    if !is_closed {
                        result.push(channel_info);
                        if limit > 0 && result.len() >= limit {
                            return result;
                        }
                    }
                }
            }
        }
        result
    }

    pub fn get_channels_by_peer(&self, node_id: Pubkey) -> impl Iterator<Item = &ChannelInfo> {
        // Use index to avoid iterating all channels
        self.node_channels
            .get(&node_id)
            .into_iter()
            .flat_map(|outpoints| outpoints.iter())
            .filter_map(move |outpoint| self.channels.get(outpoint))
    }

    pub fn get_node_outbounds(
        &self,
        node_id: Pubkey,
    ) -> impl Iterator<Item = (Pubkey, &ChannelInfo, &ChannelUpdateInfo)> {
        self.get_channels_by_peer(node_id)
            .filter(|channel| !self.offline_owned_channels.contains(channel.out_point()))
            .filter_map(move |channel| {
                let (_, to, update) = channel.direction(channel.get_send_node(node_id)?);
                Some((to, channel, update.filter(|u| u.enabled)?))
            })
    }

    pub fn get_node_inbounds(
        &self,
        node_id: Pubkey,
    ) -> impl Iterator<Item = (Pubkey, Pubkey, &ChannelInfo, &ChannelUpdateInfo)> {
        let mut channels: Vec<_> = self
            .get_channels_by_peer(node_id)
            .filter(|channel| !self.offline_owned_channels.contains(channel.out_point()))
            .filter_map(|channel| {
                let sender = match channel.get_send_node(node_id)? {
                    SentNode::Node1 => SentNode::Node2,
                    SentNode::Node2 => SentNode::Node1,
                };
                let (from, to, update) = channel.direction(sender);
                Some((from, to, channel, update.filter(|u| u.enabled)?))
            })
            .collect();

        // Prefer higher liquidity, capacity, and fresher updates when path costs tie.
        // The channel index is a HashSet, so finish with a stable outpoint order.
        channels.sort_unstable_by(|(_, _, a, a_update), (_, _, b, b_update)| {
            Self::compare_inbound_channel_candidates(a, a_update, b, b_update)
        });
        channels.into_iter()
    }

    pub(crate) fn compare_inbound_channel_candidates(
        a: &ChannelInfo,
        a_update: &ChannelUpdateInfo,
        b: &ChannelInfo,
        b_update: &ChannelUpdateInfo,
    ) -> std::cmp::Ordering {
        b_update
            .outbound_liquidity
            .cmp(&a_update.outbound_liquidity)
            .then_with(|| b.capacity().cmp(&a.capacity()))
            .then_with(|| {
                b.channel_last_update_time()
                    .cmp(&a.channel_last_update_time())
            })
            .then_with(|| a.out_point().cmp(b.out_point()))
    }

    pub fn get_source_pubkey(&self) -> Pubkey {
        self.source
    }

    /// The hosted tenant's configured LSP, not inferred from currently active channels.
    pub(crate) fn hosted_lsp(&self) -> Option<Pubkey> {
        self.hosted_lsp
    }

    pub(crate) fn mark_channel_failed(&mut self, channel_outpoint: &OutPoint) {
        if let Some(channel) = self.channels.get_mut(channel_outpoint) {
            if let Some(info) = channel.update_of_node2.as_mut() {
                info.enabled = false;
            }
            if let Some(info) = channel.update_of_node1.as_mut() {
                info.enabled = false;
            }
        }
    }

    pub(crate) fn mark_node_failed(&mut self, node_id: Pubkey) {
        // Use index to get relevant channel outpoints
        let outpoints: Vec<_> = self
            .node_channels
            .get(&node_id)
            .into_iter()
            .flat_map(|set| set.iter().cloned())
            .collect();

        for outpoint in outpoints {
            if let Some(channel) = self.channels.get_mut(&outpoint) {
                if channel.node1() == node_id {
                    if let Some(info) = channel.update_of_node2.as_mut() {
                        info.enabled = false;
                    }
                } else if let Some(info) = channel.update_of_node1.as_mut() {
                    info.enabled = false;
                }
            }
        }
    }

    pub(crate) fn track_attempt_router(&mut self, attempt: &Attempt) {
        self.reserve_attempt(&mut self.channel_stats.lock(), attempt);
    }

    pub(super) fn reserve_attempt(&self, stats: &mut GraphChannelStat, attempt: &Attempt) {
        for (from, channel_outpoint, amount) in attempt.channel_outpoints() {
            if let Some(sent_node) = self.get_channel_sent_node(channel_outpoint, from) {
                stats.add_channel(channel_outpoint, sent_node, amount);
            }
        }
    }

    pub(crate) fn untrack_attempt_router(&mut self, attempt: &Attempt) {
        for (from, channel_outpoint, amount) in attempt.channel_outpoints() {
            if let Some(sent_node) = self.get_channel_sent_node(channel_outpoint, from) {
                self.channel_stats
                    .lock()
                    .untrack_channel(channel_outpoint, sent_node, amount);
            }
        }
    }

    pub(crate) fn record_attempt_success(&mut self, attempt: &Attempt) {
        self.untrack_attempt_router(attempt);
        let session_route = &attempt.route.nodes;
        let mut result = InternalResult::default();
        result.succeed_range_pairs(session_route, 0, session_route.len() - 1);
        self.history.apply_internal_result(result);
    }

    /// Record a failed attempt without an authenticated route index.
    ///
    /// This path derives failure attribution from the error payload itself, so use it only when
    /// there is no authenticated onion-error hop available, such as first-hop/local errors or
    /// onion-error decode fallback.
    pub(crate) fn record_attempt_fail(
        &mut self,
        attempt: &Attempt,
        tlc_err: TlcErr,
        first_hop_error: bool,
    ) -> bool {
        if !first_hop_error {
            self.untrack_attempt_router(attempt);
        }
        let mut internal_result = InternalResult::default();
        let nodes = &attempt.route.nodes;
        let need_to_retry = internal_result.record_payment_fail(nodes, tlc_err);
        self.history.apply_internal_result(internal_result);
        let is_send_payment_with_router = self
            .store
            .get_payment_session(attempt.session_key())
            .is_some_and(|p| p.is_payment_with_router());
        return need_to_retry && !is_send_payment_with_router;
    }

    /// Record a failed attempt at a route index authenticated by onion error decoding.
    ///
    /// `route_index` is already mapped into `attempt.route.nodes`; the source node is index 0.
    pub(crate) fn record_attempt_fail_at_hop(
        &mut self,
        attempt: &Attempt,
        tlc_err: TlcErr,
        route_index: usize,
    ) -> bool {
        self.untrack_attempt_router(attempt);
        let mut internal_result = InternalResult::default();
        let nodes = &attempt.route.nodes;
        let session = self.store.get_payment_session(attempt.session_key());
        let is_trampoline = session.as_ref().is_some_and(|p| {
            p.request.use_trampoline_routing() || p.request.trampoline_context.is_some()
        });
        let need_to_retry = internal_result.record_payment_fail_at_hop_with_trampoline(
            nodes,
            route_index,
            tlc_err,
            is_trampoline,
        );
        self.history.apply_internal_result(internal_result);
        let is_send_payment_with_router = session.is_some_and(|p| p.is_payment_with_router());
        return need_to_retry && !is_send_payment_with_router;
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn reset(&mut self) {
        self.latest_cursor = Cursor::default();
        self.channels.clear();
        self.offline_owned_channels.clear();
        self.node_channels.clear();
        self.nodes.clear();
        self.history.reset();
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn set_source(&mut self, source: Pubkey) {
        self.source = source;
    }

    /// Get the number of find_path calls for a specific payment_hash
    #[cfg(any(feature = "metrics", test, feature = "bench"))]
    pub fn get_payment_find_path_count(&self, payment_hash: &Hash256) -> u128 {
        self.payment_find_path_stats
            .lock()
            .get(payment_hash)
            .copied()
            .unwrap_or(0)
    }

    /// Remove the find_path stats for a specific payment_hash
    #[cfg(any(feature = "metrics", test, feature = "bench"))]
    pub fn remove_payment_find_path_stats(&self, payment_hash: &Hash256) {
        self.payment_find_path_stats.lock().remove(payment_hash);
    }

    /// Returns a list of `PaymentHopData` for all nodes in the route,
    /// including the origin and the target node.
    pub fn build_route(
        &self,
        amount: u128,
        amount_low_bound: Option<u128>,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<Vec<PaymentHopData>, PathFindError> {
        self.build_route_with_jit_meta(amount, amount_low_bound, max_fee_amount, payment_data)
            .map(|(hops, _)| hops)
    }

    /// Same as [`Self::build_route`], also returning whether the route already
    /// used the bounded JIT fee-cap search so callers do not repeat the cap probe.
    pub(crate) fn build_route_with_jit_meta(
        &self,
        amount: u128,
        amount_low_bound: Option<u128>,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<(Vec<PaymentHopData>, bool), PathFindError> {
        info!(
            "entered build_route: amount: {}, amount_low_bound: {:?}, max_fee_amount: {:?}",
            amount, amount_low_bound, max_fee_amount
        );
        let source = self.get_source_pubkey();
        let target = payment_data.target_pubkey;

        if source == target && !payment_data.allow_self_payment {
            return Err(PathFindError::FeatureNotEnabled(
                "allow_self_payment is not enabled, can not pay to self".to_string(),
            ));
        }

        // Early fail: verify the source node's outbound liquidity can cover the payment amount
        // before spending time on path-finding. This check is skipped when an explicit router
        // is provided (the caller is responsible).
        if payment_data.router.is_empty() {
            let outbound_liquidities: Vec<u128> = self
                .get_node_outbounds(source)
                .filter(|(_, channel_info, _)| {
                    channel_info.udt_type_script() == &payment_data.udt_type_script
                })
                .map(|(_, channel_info, channel_update)| {
                    channel_update
                        .outbound_liquidity
                        .unwrap_or_else(|| channel_info.capacity())
                })
                .collect();

            if payment_data.allow_mpp() {
                // For MPP the payment can be split across all channels, so the total is the bound.
                let total: u128 = outbound_liquidities.iter().sum();
                if total < amount {
                    return Err(PathFindError::InsufficientBalance(format!(
                        "total outbound liquidity {total} is insufficient, required amount: {amount}"
                    )));
                }
            } else {
                // For a single-path payment the entire amount must flow through one channel.
                let max = outbound_liquidities.iter().copied().max().unwrap_or(0);
                if max < amount {
                    return Err(PathFindError::InsufficientBalance(format!(
                        "max outbound liquidity {max} is insufficient, required amount: {amount}"
                    )));
                }
            }
        }

        let path = self.resolve_route(
            source,
            amount,
            amount_low_bound,
            max_fee_amount,
            payment_data,
        )?;

        let hops = self.build_router_from_path(
            &path.hops,
            path.amount,
            payment_data,
            path.trampoline_onion,
            path.final_hop_expiry_delta_override,
        )?;
        Ok((hops, path.used_jit_fee_cap))
    }

    fn is_node_support_trampoline_routing(&self, node: &Pubkey) -> bool {
        self.nodes
            .get(node)
            .map(|node_info| node_info.features.supports_trampoline_routing())
            .unwrap_or(true)
    }

    fn resolve_route(
        &self,
        source: Pubkey,
        amount: u128,
        amount_low_bound: Option<u128>,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<ResolvedRoute, PathFindError> {
        if !payment_data.router.is_empty() {
            // If a router is explicitly provided, use it.
            self.validate_explicit_route(source, &payment_data.router, payment_data)?;
            return Ok(ResolvedRoute {
                hops: payment_data.router.clone(),
                amount,
                trampoline_onion: None,
                final_hop_expiry_delta_override: None,
                used_jit_fee_cap: false,
            });
        }

        if payment_data.use_trampoline_routing() {
            let res = self.find_trampoline_route(source, amount, max_fee_amount, payment_data)?;
            debug!(
                "found trampoline route: {:?}, amount_to_trampoline: {}",
                res.hops, res.amount
            );
            return Ok(res);
        }

        let amount_low_bound = amount_low_bound.unwrap_or(u128::MAX);
        match self.find_path_with_payment_data(source, amount, max_fee_amount, payment_data) {
            Ok(route) => Ok(ResolvedRoute {
                hops: route,
                amount,
                trampoline_onion: None,
                final_hop_expiry_delta_override: None,
                used_jit_fee_cap: false,
            }),
            Err(PathFindError::NoPathFound) | Err(PathFindError::TlcMinValue(_))
                if payment_data.allow_mpp() && amount_low_bound < amount =>
            {
                let (hops, amount) = self
                    .binary_find_path_in_range(
                        source,
                        amount.saturating_sub(1),
                        amount_low_bound,
                        max_fee_amount,
                        payment_data,
                    )
                    .map_err(|_| PathFindError::NoPathFound)?;
                Ok(ResolvedRoute {
                    hops,
                    amount,
                    trampoline_onion: None,
                    final_hop_expiry_delta_override: None,
                    used_jit_fee_cap: false,
                })
            }
            Err(err) => Err(err),
        }
    }

    fn validate_explicit_route(
        &self,
        source: Pubkey,
        route: &[RouterHop],
        payment_data: &SendPaymentState,
    ) -> Result<(), PathFindError> {
        let mut from = source;
        let mut previous_hop: Option<&RouterHop> = None;
        let route_tlc_expiry_limit = self.route_tlc_expiry_limit(payment_data.tlc_expiry_limit)?;

        for hop in route {
            if hop.amount_received == 0 {
                return Err(PathFindError::Amount(
                    "route hop amount_received must be greater than 0".to_string(),
                ));
            }
            if hop.incoming_tlc_expiry > route_tlc_expiry_limit {
                return Err(PathFindError::Overflow(format!(
                    "route hop incoming_tlc_expiry {} exceeds tlc_expiry_limit {} after random expiry reserve",
                    hop.incoming_tlc_expiry, payment_data.tlc_expiry_limit
                )));
            }

            if payment_data
                .channel_stats
                .blocks_channel(&hop.channel_outpoint)
            {
                return Err(PathFindError::NoPathFound);
            }

            let (Some(channel_info), Some(channel_update)) =
                self.get_outbound_channel_info_and_update(&hop.channel_outpoint, from)
            else {
                return Err(PathFindError::NoPathFound);
            };

            if !channel_update.enabled {
                return Err(PathFindError::NoPathFound);
            }

            let expected_target = if channel_info.node1() == from {
                channel_info.node2()
            } else {
                channel_info.node1()
            };
            if expected_target != hop.target {
                return Err(PathFindError::NoPathFound);
            }

            if &payment_data.udt_type_script != channel_info.udt_type_script() {
                return Err(PathFindError::NoPathFound);
            }

            if hop.amount_received > channel_info.capacity() {
                return Err(PathFindError::InsufficientBalance(format!(
                    "route hop amount {} exceeds channel capacity {}",
                    hop.amount_received,
                    channel_info.capacity()
                )));
            }

            if let Some(balance) = channel_update.outbound_liquidity {
                if hop.amount_received > balance {
                    return Err(PathFindError::InsufficientBalance(format!(
                        "route hop amount {} exceeds outbound liquidity {}",
                        hop.amount_received, balance
                    )));
                }
            }

            if hop.amount_received < channel_update.tlc_minimum_value && !payment_data.allow_mpp() {
                return Err(PathFindError::TlcMinValue(channel_update.tlc_minimum_value));
            }

            if let Some(previous_hop) = previous_hop {
                let required_expiry = checked_add_u64(
                    hop.incoming_tlc_expiry,
                    channel_update.tlc_expiry_delta,
                    "explicit route incoming_tlc_expiry",
                )?;
                if previous_hop.incoming_tlc_expiry < required_expiry {
                    return Err(PathFindError::Other(
                        "route hop incoming_tlc_expiry is too small".to_string(),
                    ));
                }

                let fee =
                    calculate_tlc_forward_fee(hop.amount_received, channel_update.fee_rate as u128)
                        .map_err(|err| {
                            PathFindError::Overflow(format!(
                                "calculate_tlc_forward_fee error: {:?}",
                                err
                            ))
                        })?;
                let required_amount = hop.amount_received.checked_add(fee).ok_or_else(|| {
                    PathFindError::Overflow(format!(
                        "explicit route amount_received overflow: {} + {}",
                        hop.amount_received, fee
                    ))
                })?;
                if previous_hop.amount_received < required_amount {
                    return Err(PathFindError::Amount(
                        "route hop amount_received is too small for forwarding fee".to_string(),
                    ));
                }
            }

            previous_hop = Some(hop);
            from = hop.target;
        }

        if route
            .last()
            .is_some_and(|hop| hop.incoming_tlc_expiry < payment_data.final_tlc_expiry_delta)
        {
            return Err(PathFindError::Other(
                "final route hop incoming_tlc_expiry is too small".to_string(),
            ));
        }

        Ok(())
    }

    /// Build the trampoline onion and resolved route once hop fees and the outer path are known.
    ///
    /// `find_trampoline_route` and the JIT fee split both finish here.
    fn pack_trampoline_route(
        &self,
        parts: TrampolineRouteParts<'_>,
    ) -> Result<ResolvedRoute, PathFindError> {
        let TrampolineRouteParts {
            hops,
            fees,
            route_to_trampoline,
            resolved_amount,
            final_amount,
            payment_data,
            route_tlc_expiry_limit,
            final_hop_expiry_delta,
        } = parts;
        let target = payment_data.target_pubkey;
        let mut payloads: Vec<TrampolineHopPayload> = Vec::with_capacity(hops.len() + 1);
        for (idx, _node) in hops.iter().enumerate() {
            let is_last_trampoline = idx + 1 == hops.len();
            let next_node_id = if is_last_trampoline {
                target
            } else {
                hops[idx + 1]
            };
            let remaining_trampoline_hops = if is_last_trampoline {
                &[][..]
            } else {
                &hops[(idx + 1)..]
            };
            payloads.push(TrampolineHopPayload::Forward {
                next_node_id,
                amount_to_forward: checked_add_u128(
                    final_amount,
                    checked_sum_u128(fees[idx + 1..].iter().copied(), "trampoline fees")?,
                    "trampoline forward amount",
                )?,
                build_max_fee_amount: fees[idx],
                hash_algorithm: payment_data.hash_algorithm(),
                tlc_expiry_limit: payment_data.tlc_expiry_limit,
                tlc_expiry_delta: self.trampoline_forward_expiry_delta(
                    payment_data.final_tlc_expiry_delta,
                    remaining_trampoline_hops,
                    route_tlc_expiry_limit,
                )?,
                max_parts: if payment_data.allow_mpp() {
                    Some(payment_data.max_parts() as u64)
                } else {
                    None
                },
            });
        }
        payloads.push(TrampolineHopPayload::Final {
            final_amount,
            final_tlc_expiry_delta: payment_data.final_tlc_expiry_delta,
            payment_preimage: payment_data.preimage,
            custom_records: payment_data.custom_records.clone(),
        });

        let mut trampoline_path: Vec<Pubkey> = hops.to_vec();
        trampoline_path.push(target);
        let (trampoline_packet, _session_key) = TrampolineOnionPacket::create_with_session_key_fn(
            || Privkey::from_slice(KeyPair::generate_random_key().as_ref()),
            trampoline_path,
            payloads,
            Some(payment_data.payment_hash.as_ref().to_vec()),
            SECP256K1,
        )
        .map_err(|err| {
            PathFindError::Other(format!("failed to build trampoline onion packet: {err}"))
        })?;

        Ok(ResolvedRoute {
            hops: route_to_trampoline,
            amount: resolved_amount,
            trampoline_onion: Some(trampoline_packet.into_bytes()),
            final_hop_expiry_delta_override: Some(final_hop_expiry_delta),
            used_jit_fee_cap: false,
        })
    }

    fn find_trampoline_route(
        &self,
        source: Pubkey,
        final_amount: u128,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<ResolvedRoute, PathFindError> {
        let target = payment_data.target_pubkey;
        let max_fee_amount = max_fee_amount.or(payment_data.max_fee_amount);
        let Some(hops) = payment_data.trampoline_hops().filter(|h| !h.is_empty()) else {
            return Err(PathFindError::NoPathFound);
        };

        let first = hops[0];
        if first == source || first == target {
            return Err(PathFindError::FeatureNotEnabled(
                "invalid trampoline_hops: first hop must not be source/target".to_string(),
            ));
        }
        if !self.is_node_support_trampoline_routing(&first)
            || hops
                .iter()
                .any(|n| !self.is_node_support_trampoline_routing(n))
        {
            return Err(PathFindError::FeatureNotEnabled(
                "invalid trampoline_hops: a hop does not support trampoline routing".to_string(),
            ));
        }

        let Some(max_fee_amount) = max_fee_amount else {
            return Err(PathFindError::Other(
                "max_fee_amount is required for trampoline routing".to_string(),
            ));
        };
        // `Some(0)` is a quote of zero. An omitted open fee on a trampoline hop
        // that advertises `JIT_CHANNEL` also uses the JIT fee path with `open_fee = 0`
        // so payers do not donate their entire fee cap. Other nodes use ordinary splitting.
        let jit_open_fee = payment_data.payment_invoice().and_then(|invoice| {
            if let Some(fee) = invoice.jit_open_fee() {
                Some(fee)
            } else {
                let provider = Pubkey::from(*invoice.trampoline_route_hint()?);
                if hops.last() == Some(&provider)
                    && self
                        .get_node(&provider)
                        .is_some_and(|node| node.features.supports_jit_channel())
                {
                    Some(0)
                } else {
                    None
                }
            }
        });
        if let Some(open_fee) = jit_open_fee {
            if payment_data.probe_jit_routing_fee_at_cap {
                let min_fee = if open_fee > 0 {
                    open_fee.saturating_add(1)
                } else {
                    1
                };
                return self.find_jit_route_spending_fee_cap(
                    source,
                    final_amount,
                    max_fee_amount,
                    min_fee,
                    hops,
                    payment_data,
                );
            }
            if payment_data.probe_jit_routing_fee {
                let generous = jit_probe_hop_fee(final_amount)?;
                let minimal = calculate_tlc_forward_fee(final_amount, DEFAULT_FEE_RATE as u128)
                    .map_err(|err| PathFindError::Other(format!("invalid JIT probe fee: {err}")))?
                    .max(1);
                if generous > open_fee && generous <= max_fee_amount {
                    if let Ok(route) = self.find_jit_trampoline_route(
                        source,
                        final_amount,
                        max_fee_amount,
                        generous,
                        hops,
                        payment_data,
                    ) {
                        return Ok(route);
                    }
                }
                if minimal > open_fee && minimal <= max_fee_amount {
                    if let Ok(route) = self.find_jit_trampoline_route(
                        source,
                        final_amount,
                        max_fee_amount,
                        minimal,
                        hops,
                        payment_data,
                    ) {
                        return Ok(route);
                    }
                }
                let min_fee = if open_fee > 0 {
                    open_fee.saturating_add(1)
                } else {
                    1
                };
                return self.find_jit_route_spending_fee_cap(
                    source,
                    final_amount,
                    max_fee_amount,
                    min_fee,
                    hops,
                    payment_data,
                );
            }
            let routed_fee = if payment_data.charge_jit_open_fee || open_fee == 0 {
                open_fee
            } else {
                jit_probe_hop_fee(final_amount)?.min(open_fee)
            };
            return self.find_jit_trampoline_route(
                source,
                final_amount,
                max_fee_amount,
                routed_fee,
                hops,
                payment_data,
            );
        }

        let low_total_trampoline_fee = self.estimate_trampoline_fee(final_amount, 1, hops)?;
        let mut fees = vec![0u128; hops.len()];

        if max_fee_amount < low_total_trampoline_fee {
            let high_total_trampoline_fee = self.estimate_trampoline_fee(final_amount, 10, hops)?;
            return Err(PathFindError::Other(format!(
                    "max_fee_amount is too low for trampoline routing: recommend_minimal_fee={}, maximal_fee={} current_fee={}",
                    low_total_trampoline_fee, high_total_trampoline_fee, max_fee_amount
                )));
        }
        let route_tlc_expiry_limit = self.route_tlc_expiry_limit(payment_data.tlc_expiry_limit)?;
        let trampoline_forward_expiry_delta = self.trampoline_forward_expiry_delta(
            payment_data.final_tlc_expiry_delta,
            hops,
            route_tlc_expiry_limit,
        )?;

        let mut route_to_trampoline = self.find_path(
            source,
            first,
            Some(checked_add_u128(
                final_amount,
                max_fee_amount,
                "trampoline route amount",
            )?),
            Some(max_fee_amount),
            payment_data.udt_type_script.clone(),
            trampoline_forward_expiry_delta,
            route_tlc_expiry_limit,
            payment_data.allow_self_payment,
            &payment_data.hop_hints,
            &payment_data.channel_stats,
            false,
        )?;

        if route_to_trampoline.is_empty() {
            return Err(PathFindError::NoPathFound);
        }

        let source_side_amount = route_to_trampoline[0].amount_received;
        let first_trampoline_amount = route_to_trampoline
            .last()
            .expect("already checked")
            .amount_received;
        let first_hop_fee =
            source_side_amount
                .checked_sub(first_trampoline_amount)
                .ok_or_else(|| {
                    PathFindError::Other(format!(
                        "invalid trampoline route amounts: source_side_amount={} first_trampoline_amount={}",
                        source_side_amount, first_trampoline_amount
                    ))
                })?;

        if first_hop_fee > max_fee_amount {
            return Err(PathFindError::Other(format!(
                "max_fee_amount is too low for trampoline routing: first_hop_fee={} current_fee={}",
                first_hop_fee, max_fee_amount
            )));
        }

        // The outer route was found with the full fee budget delivered to the first trampoline.
        // Deduct the outer route fee from every visible hop so the source-side amount remains
        // final_amount + max_fee_amount while the first trampoline only receives the inner budget.
        for r in route_to_trampoline.iter_mut() {
            r.amount_received = r.amount_received.saturating_sub(first_hop_fee);
        }

        let remaining_fee = max_fee_amount.saturating_sub(first_hop_fee);

        if remaining_fee < low_total_trampoline_fee {
            let high_total_trampoline_fee = self.estimate_trampoline_fee(final_amount, 10, hops)?;
            let recommend_minimal_fee = checked_add_u128(
                first_hop_fee,
                low_total_trampoline_fee,
                "trampoline minimal fee",
            )?;
            let maximal_fee = checked_add_u128(
                first_hop_fee,
                high_total_trampoline_fee,
                "trampoline maximal fee",
            )?;
            return Err(PathFindError::Other(format!(
                "max_fee_amount is too low for trampoline routing: recommend_minimal_fee={}, maximal_fee={} current_fee={}",
                recommend_minimal_fee, maximal_fee, max_fee_amount
            )));
        }

        let slots = fees.len() as u128;
        let base = remaining_fee / slots;
        let remainder = (remaining_fee % slots) as usize;
        fees.iter_mut().for_each(|b| *b = base);
        for fee in fees.iter_mut().take(remainder) {
            *fee = fee.saturating_add(1);
        }

        if fees.contains(&0) {
            return Err(PathFindError::Other(
                "max_fee_amount is too low for trampoline routing: fee for a trampoline hop is zero"
                    .to_string(),
            ));
        }

        let resolved_amount =
            checked_add_u128(final_amount, remaining_fee, "trampoline resolved amount")?;
        return self.pack_trampoline_route(TrampolineRouteParts {
            hops,
            fees: &fees,
            route_to_trampoline,
            resolved_amount,
            final_amount,
            payment_data,
            route_tlc_expiry_limit,
            final_hop_expiry_delta: trampoline_forward_expiry_delta,
        });
    }

    /// Route a JIT payment so the liquidity node is paid exactly `open_fee`.
    ///
    /// Hops before that node are paid from the rest of the fee cap. The unused
    /// part of the cap is not added to the liquidity node's trampoline fee.
    fn plan_jit_trampoline_route(
        &self,
        source: Pubkey,
        final_amount: u128,
        max_fee_amount: u128,
        open_fee: u128,
        hops: &[Pubkey],
        payment_data: &SendPaymentState,
    ) -> Result<PlannedJitRoute, PathFindError> {
        self.plan_jit_trampoline_route_with_policy(
            source,
            final_amount,
            max_fee_amount,
            open_fee,
            hops,
            payment_data,
            JitIntermediateFeePolicy::PreferGenerousOrScale,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_jit_trampoline_route_with_policy(
        &self,
        source: Pubkey,
        final_amount: u128,
        max_fee_amount: u128,
        open_fee: u128,
        hops: &[Pubkey],
        payment_data: &SendPaymentState,
        policy: JitIntermediateFeePolicy,
    ) -> Result<PlannedJitRoute, PathFindError> {
        if payment_data.payment_invoice().is_some_and(|invoice| {
            invoice.jit_open_fee().is_some()
                && invoice
                    .trampoline_route_hint()
                    .is_none_or(|provider| hops.last().copied() != Some(Pubkey::from(*provider)))
        }) {
            return Err(PathFindError::Other(
                "JIT open fee must be paid to the invoice trampoline route hint".to_string(),
            ));
        }
        let routing_budget = max_fee_amount.checked_sub(open_fee).ok_or_else(|| {
            PathFindError::Other(format!(
                "max_fee_amount {max_fee_amount} does not cover the invoice JIT open fee {open_fee}"
            ))
        })?;
        // Ten times the default rate is headroom for hops that charge more than
        // the default. A cap that covers the default rate but not that headroom
        // still pays the default rate. It does not reject the route.
        let generous = self.jit_trampoline_hop_fees(final_amount, open_fee, hops, 10)?;
        let minimal = self.jit_trampoline_hop_fees(final_amount, open_fee, hops, 1)?;
        let last = generous.len() - 1;
        let generous_routing = checked_sum_u128(
            generous[..last].iter().copied(),
            "JIT trampoline routing fees",
        )?;
        let minimal_routing = checked_sum_u128(
            minimal[..last].iter().copied(),
            "JIT trampoline routing fees",
        )?;
        let route_tlc_expiry_limit = self.route_tlc_expiry_limit(payment_data.tlc_expiry_limit)?;
        let trampoline_forward_expiry_delta = self.trampoline_forward_expiry_delta(
            payment_data.final_tlc_expiry_delta,
            hops,
            route_tlc_expiry_limit,
        )?;
        let try_plan = |chosen_fees: Vec<u128>, chosen_intermediate: u128| {
            let path_max_fee = routing_budget - chosen_intermediate;
            let delivered = checked_add_u128(
                final_amount,
                checked_sum_u128(chosen_fees.iter().copied(), "JIT trampoline fees")?,
                "JIT amount delivered to liquidity node",
            )?;
            let route_to_trampoline = self
                .find_path(
                    source,
                    hops[0],
                    Some(delivered),
                    Some(path_max_fee),
                    payment_data.udt_type_script.clone(),
                    trampoline_forward_expiry_delta,
                    route_tlc_expiry_limit,
                    payment_data.allow_self_payment,
                    &payment_data.hop_hints,
                    &payment_data.channel_stats,
                    false,
                )
                .map_err(|err| match err {
                    PathFindError::NoPathFound => PathFindError::Other(format!(
                        "no route to the JIT liquidity node that leaves the open fee {open_fee} intact"
                    )),
                    other => other,
                })?;
            if route_to_trampoline.is_empty() {
                return Err(PathFindError::NoPathFound);
            }
            let received = route_to_trampoline
                .last()
                .expect("route has a hop")
                .amount_received;
            if received != delivered {
                return Err(PathFindError::Other(format!(
                    "JIT route delivered {received}, expected {delivered}"
                )));
            }
            Ok(PlannedJitRoute {
                fees: chosen_fees,
                route_to_trampoline,
                delivered,
                route_tlc_expiry_limit,
                trampoline_forward_expiry_delta,
            })
        };
        let generous_ref = generous.clone();
        let scale_from_base = |base_plan: PlannedJitRoute,
                               base_fees: &[u128],
                               base_routing: u128|
         -> PlannedJitRoute {
            if last == 0 {
                return base_plan;
            }
            let outer_fee = base_plan
                .route_to_trampoline
                .first()
                .map(|h| h.amount_received.saturating_sub(base_plan.delivered))
                .unwrap_or(0);
            let target_intermediate = routing_budget.saturating_sub(outer_fee);
            let extra = target_intermediate.saturating_sub(base_routing);
            if extra == 0 {
                return base_plan;
            }
            let total_headroom: u128 = (0..last)
                .map(|i| generous_ref[i].saturating_sub(base_fees[i]))
                .fold(0u128, u128::saturating_add);
            if total_headroom == 0 {
                return base_plan;
            }
            let build_scaled = |ratio_num: u128| -> (Vec<u128>, u128) {
                let mut scaled = base_fees.to_vec();
                let mut added = 0u128;
                for i in 0..last {
                    let headroom = generous_ref[i].saturating_sub(base_fees[i]);
                    if headroom == 0 {
                        continue;
                    }
                    let bump = if let Some(prod) = ratio_num.checked_mul(headroom) {
                        prod / total_headroom
                    } else {
                        let q = headroom / total_headroom;
                        let r = headroom % total_headroom;
                        q.saturating_mul(ratio_num).saturating_add(
                            r.checked_mul(ratio_num).map_or(0, |p| p / total_headroom),
                        )
                    }
                    .min(headroom);
                    scaled[i] = scaled[i].saturating_add(bump);
                    added = added.saturating_add(bump);
                }
                (scaled, base_routing.saturating_add(added))
            };
            let max_ratio = extra.min(total_headroom);
            let (scaled, scaled_intermediate) = build_scaled(max_ratio);
            if scaled_intermediate > base_routing && scaled_intermediate <= target_intermediate {
                if let Ok(scaled_plan) = try_plan(scaled, scaled_intermediate) {
                    return scaled_plan;
                }
            }
            // When outer_fee > 0, adding the full `extra` to intermediate hops
            // can raise delivered enough for proportional outer fees to exceed
            // `routing_budget - scaled_intermediate`. Binary-search for the
            // largest feasible scale factor instead of falling back to 1x.
            let mut low = 1u128;
            let mut high = max_ratio.saturating_sub(1);
            let mut best: Option<PlannedJitRoute> = None;
            for _ in 0..MAX_JIT_FEE_SEARCH_STEPS {
                if low > high {
                    break;
                }
                let mid = low + (high - low) / 2;
                let (mid_fees, mid_intermediate) = build_scaled(mid);
                if mid_intermediate <= base_routing || mid_intermediate > routing_budget {
                    if mid_intermediate <= base_routing {
                        low = mid.saturating_add(1);
                    } else {
                        high = mid - 1;
                    }
                    continue;
                }
                match try_plan(mid_fees, mid_intermediate) {
                    Ok(plan) => {
                        best = Some(plan);
                        low = mid.saturating_add(1);
                    }
                    Err(_) => {
                        high = mid - 1;
                    }
                }
            }
            best.unwrap_or(base_plan)
        };
        match policy {
            JitIntermediateFeePolicy::RequireGenerous => {
                if routing_budget < generous_routing {
                    return Err(PathFindError::Other(format!(
                        "routing budget {routing_budget} does not cover generous intermediate JIT fees {generous_routing}"
                    )));
                }
                try_plan(generous, generous_routing)
            }
            JitIntermediateFeePolicy::BalancedShare => {
                let mut balanced = minimal.clone();
                for i in 0..last {
                    let headroom = generous_ref[i].saturating_sub(minimal[i]);
                    balanced[i] = balanced[i].saturating_add(headroom / 4);
                }
                let balanced_routing = checked_sum_u128(
                    balanced[..last].iter().copied(),
                    "JIT trampoline routing fees",
                )?;
                if routing_budget < balanced_routing {
                    return Err(PathFindError::Other(format!(
                        "routing budget {routing_budget} does not cover balanced intermediate JIT fees {balanced_routing}"
                    )));
                }
                let balanced_plan = try_plan(balanced.clone(), balanced_routing)?;
                if generous_routing > balanced_routing {
                    Ok(scale_from_base(balanced_plan, &balanced, balanced_routing))
                } else {
                    Ok(balanced_plan)
                }
            }
            JitIntermediateFeePolicy::PreferGenerousOrScale => {
                let (fees, intermediate_fees) = choose_jit_trampoline_fees(
                    generous,
                    minimal.clone(),
                    routing_budget,
                    open_fee,
                    max_fee_amount,
                )?;
                match try_plan(fees, intermediate_fees) {
                    Ok(planned) => {
                        if intermediate_fees == minimal_routing
                            && generous_routing > minimal_routing
                        {
                            Ok(scale_from_base(planned, &minimal, minimal_routing))
                        } else {
                            Ok(planned)
                        }
                    }
                    Err(err) => {
                        // When generous (10x) fails because the outer path needs more fee headroom,
                        // plan minimal (1x) first and then scale intermediate hop fees proportionally
                        // up to generous[i] so multi-hop trampoline fees do not fall off a 10x -> 1x cliff.
                        if intermediate_fees > minimal_routing && minimal_routing <= routing_budget
                        {
                            let minimal_plan = try_plan(minimal.clone(), minimal_routing)?;
                            Ok(scale_from_base(minimal_plan, &minimal, minimal_routing))
                        } else {
                            Err(err)
                        }
                    }
                }
            }
        }
    }

    fn find_jit_trampoline_route(
        &self,
        source: Pubkey,
        final_amount: u128,
        max_fee_amount: u128,
        open_fee: u128,
        hops: &[Pubkey],
        payment_data: &SendPaymentState,
    ) -> Result<ResolvedRoute, PathFindError> {
        let planned = self.plan_jit_trampoline_route(
            source,
            final_amount,
            max_fee_amount,
            open_fee,
            hops,
            payment_data,
        )?;
        self.pack_trampoline_route(TrampolineRouteParts {
            hops,
            fees: &planned.fees,
            route_to_trampoline: planned.route_to_trampoline,
            resolved_amount: planned.delivered,
            final_amount,
            payment_data,
            route_tlc_expiry_limit: planned.route_tlc_expiry_limit,
            final_hop_expiry_delta: planned.trampoline_forward_expiry_delta,
        })
    }

    /// Largest fee the liquidity node can take while a route to it still fits the cap.
    ///
    /// The public hops in front of that node are paid from the same cap, and their
    /// fee grows with the amount delivered, so the remainder is found by bounded search
    /// before packing the trampoline onion once.
    fn find_jit_route_spending_fee_cap(
        &self,
        source: Pubkey,
        final_amount: u128,
        max_fee_amount: u128,
        min_fee: u128,
        hops: &[Pubkey],
        payment_data: &SendPaymentState,
    ) -> Result<ResolvedRoute, PathFindError> {
        let search_with_policy = |policy: JitIntermediateFeePolicy| -> Option<PlannedJitRoute> {
            let mut low = min_fee.max(1);
            let mut high = max_fee_amount;
            let mut best: Option<PlannedJitRoute> = None;
            for _ in 0..MAX_JIT_FEE_SEARCH_STEPS {
                if low > high {
                    break;
                }
                let fee = low + (high - low) / 2;
                match self.plan_jit_trampoline_route_with_policy(
                    source,
                    final_amount,
                    max_fee_amount,
                    fee,
                    hops,
                    payment_data,
                    policy,
                ) {
                    Ok(planned) => {
                        best = Some(planned);
                        low = fee.saturating_add(1);
                    }
                    Err(_) => {
                        if fee == 0 {
                            break;
                        }
                        high = fee - 1;
                    }
                }
            }
            if best.is_none() && low <= high {
                if let Ok(planned) = self.plan_jit_trampoline_route_with_policy(
                    source,
                    final_amount,
                    max_fee_amount,
                    low,
                    hops,
                    payment_data,
                    policy,
                ) {
                    best = Some(planned);
                }
            }
            best
        };
        let last = hops.len() - 1;
        let planned = if hops.len() >= 2 {
            let generous_candidate = search_with_policy(JitIntermediateFeePolicy::RequireGenerous);
            let generous_is_useful = generous_candidate.as_ref().is_some_and(|planned| {
                !payment_data.probe_jit_routing_fee_at_cap
                    || jit_probe_hop_fee(final_amount)
                        .is_ok_and(|g| planned.fees[last] > g || g >= max_fee_amount)
            });
            if generous_is_useful {
                generous_candidate
            } else {
                search_with_policy(JitIntermediateFeePolicy::BalancedShare)
                    .or(generous_candidate)
                    .or_else(|| search_with_policy(JitIntermediateFeePolicy::PreferGenerousOrScale))
            }
        } else {
            search_with_policy(JitIntermediateFeePolicy::PreferGenerousOrScale)
        }
        .ok_or_else(|| {
            PathFindError::Other(
                "max_fee_amount does not leave a routing fee for the JIT liquidity node"
                    .to_string(),
            )
        })?;
        let mut route = self.pack_trampoline_route(TrampolineRouteParts {
            hops,
            fees: &planned.fees,
            route_to_trampoline: planned.route_to_trampoline,
            resolved_amount: planned.delivered,
            final_amount,
            payment_data,
            route_tlc_expiry_limit: planned.route_tlc_expiry_limit,
            final_hop_expiry_delta: planned.trampoline_forward_expiry_delta,
        })?;
        route.used_jit_fee_cap = true;
        Ok(route)
    }

    /// Last hop fee is the quoted JIT open fee. Earlier trampoline hops get a
    /// routing budget based on the default fee rate, paid from the fee cap above that quote.
    fn jit_trampoline_hop_fees(
        &self,
        final_amount: u128,
        open_fee: u128,
        hops: &[Pubkey],
        hop_multiple: u128,
    ) -> Result<Vec<u128>, PathFindError> {
        let mut fees = vec![0u128; hops.len()];
        let last = hops.len() - 1;
        fees[last] = open_fee;
        let mut amount_to_deliver = checked_add_u128(final_amount, open_fee, "JIT open fee")?;
        for idx in (0..last).rev() {
            let one_hop_fee =
                calculate_tlc_forward_fee(amount_to_deliver, DEFAULT_FEE_RATE as u128).map_err(
                    |err| PathFindError::Other(format!("invalid JIT trampoline fee: {err}")),
                )?;
            let fee = checked_mul_u128(one_hop_fee.max(1), hop_multiple, "JIT trampoline hop fee")?;
            fees[idx] = fee;
            amount_to_deliver =
                checked_add_u128(amount_to_deliver, fee, "JIT trampoline forward amount")?;
        }
        Ok(fees)
    }

    #[allow(unused)]
    fn estimate_trampoline_fee(
        &self,
        final_amount: u128,
        forward_hops_num: usize,
        hops: &[Pubkey],
    ) -> Result<u128, PathFindError> {
        let mut forward_amounts = vec![0u128; hops.len()];
        let mut next_amount_to_forward = final_amount;
        for (idx, _hop) in hops.iter().enumerate().rev() {
            forward_amounts[idx] = next_amount_to_forward;

            let fee = calculate_tlc_forward_fee(next_amount_to_forward, DEFAULT_FEE_RATE as u128)
                .map_err(|e| {
                PathFindError::Other(format!("invalid trampoline_hops fee_rate: {e}"))
            })?;
            let fee = checked_mul_u128(fee, forward_hops_num as u128, "trampoline forwarding fee")?;

            next_amount_to_forward =
                checked_add_u128(next_amount_to_forward, fee, "trampoline amount to forward")?;
        }

        let amount_to_first_trampoline = next_amount_to_forward;
        let total_fee = amount_to_first_trampoline.saturating_sub(final_amount);
        Ok(total_fee)
    }

    fn trampoline_forward_expiry_delta(
        &self,
        base_final: u64,
        remaining_trampoline_hops: &[Pubkey],
        tlc_expiry_limit: u64,
    ) -> Result<u64, PathFindError> {
        let remaining_segments = u64::try_from(remaining_trampoline_hops.len()).map_err(|_| {
            PathFindError::Other("trampoline tlc_expiry_delta overflow".to_string())
        })?;
        let segment_budget = DEFAULT_TLC_EXPIRY_DELTA
            .checked_mul(TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT)
            .and_then(|budget| budget.checked_add(MIN_TLC_EXPIRY_DELTA))
            .ok_or_else(|| {
                PathFindError::Other("trampoline tlc_expiry_delta overflow".to_string())
            })?;
        let slack = segment_budget
            .checked_mul(remaining_segments)
            .ok_or_else(|| {
                PathFindError::Other("trampoline tlc_expiry_delta overflow".to_string())
            })?;

        let base_final = base_final.max(MIN_TLC_EXPIRY_DELTA);
        let total = base_final.checked_add(slack).ok_or_else(|| {
            PathFindError::Other("trampoline tlc_expiry_delta overflow".to_string())
        })?;

        if total > tlc_expiry_limit {
            return Err(PathFindError::Other(format!(
                "trampoline tlc_expiry_delta exceeds tlc_expiry_limit: {} > {}",
                total, tlc_expiry_limit
            )));
        }

        Ok(total)
    }

    fn find_path_with_payment_data(
        &self,
        source: Pubkey,
        amount: u128,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<Vec<RouterHop>, PathFindError> {
        #[cfg(any(feature = "metrics", test))]
        {
            let mut stats = self.payment_find_path_stats.lock();
            *stats.entry(payment_data.payment_hash).or_insert(0) += 1;
        }

        let route_tlc_expiry_limit = self.route_tlc_expiry_limit(payment_data.tlc_expiry_limit)?;
        self.find_path(
            source,
            payment_data.target_pubkey,
            Some(amount),
            max_fee_amount,
            payment_data.udt_type_script.clone(),
            payment_data.final_tlc_expiry_delta,
            route_tlc_expiry_limit,
            payment_data.allow_self_payment,
            &payment_data.hop_hints,
            &payment_data.channel_stats,
            payment_data.allow_mpp(),
        )
    }

    pub fn find_path_max_capacity(
        &self,
        payment_data: &SendPaymentState,
    ) -> Result<u128, PathFindError> {
        #[cfg(any(feature = "metrics", test))]
        {
            let mut stats = self.payment_find_path_stats.lock();
            *stats.entry(payment_data.payment_hash).or_insert(0) += 1;
        }

        let route_tlc_expiry_limit = self.route_tlc_expiry_limit(payment_data.tlc_expiry_limit)?;
        match self.find_path(
            self.get_source_pubkey(),
            payment_data.target_pubkey,
            None,
            None,
            payment_data.udt_type_script.clone(),
            payment_data.final_tlc_expiry_delta,
            route_tlc_expiry_limit,
            payment_data.allow_self_payment,
            &payment_data.hop_hints,
            &payment_data.channel_stats,
            payment_data.allow_mpp(),
        ) {
            Ok(p) => Ok(p.last().expect("must got hop").amount_received),
            Err(err) => Err(err),
        }
    }

    // This function attempts to find a path for the given `amount` using max capacity search.
    // It will try to find the largest feasible sub-amount that can be sent.
    fn binary_find_path_in_range(
        &self,
        source: Pubkey,
        amount: u128,
        amount_low_bound: u128,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<(Vec<RouterHop>, u128), PathFindError> {
        debug!(
            "find_path_in_range (max capacity) for amount: {} low_bound: {} max_fee_amount: {:?}",
            amount, amount_low_bound, max_fee_amount
        );
        let mut low = amount_low_bound;
        let mut high = amount;

        let direct_channel_amounts: Vec<_> = self
            .get_node_outbounds(source)
            .filter_map(|(_, channel_info, update_info)| {
                if channel_info.udt_type_script == payment_data.udt_type_script {
                    Some(update_info.outbound_liquidity.unwrap_or(0))
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        let max_liquidity = direct_channel_amounts.iter().max().copied().unwrap_or(0);
        high = high.min(max_liquidity);

        const MAX_BINARY_SEARCH_ITERATIONS: usize = 10;
        let mut best_route_found: Option<Vec<RouterHop>> = None;
        let mut amount_for_best_route: u128 = 0;
        let mut iterations = 0;

        while low <= high && iterations < MAX_BINARY_SEARCH_ITERATIONS {
            iterations += 1;

            let mid = low + (high - low) / 2;
            debug!(
                "binary_find_path_in_range iterations: {} mid: {}",
                iterations, mid
            );
            match self.find_path_with_payment_data(source, mid, max_fee_amount, payment_data) {
                Ok(route) => {
                    // Try to find the max capacity on this path up to `amount`.
                    // the binary check in find_max_routable_amount_on_path is cheaper
                    let (optimized_route, optimized_amount) = self
                        .find_max_routable_amount_on_path(
                            &route,
                            source,
                            mid,
                            amount,
                            max_fee_amount,
                            payment_data,
                        );

                    if optimized_amount == amount {
                        return Ok((optimized_route, amount));
                    }

                    if optimized_amount > amount_for_best_route {
                        best_route_found = Some(optimized_route);
                        amount_for_best_route = optimized_amount;
                    }

                    low = optimized_amount.saturating_add(1);
                }
                Err(PathFindError::NoPathFound) => {
                    // `mid` is too high, try smaller.
                    high = mid.saturating_sub(1);
                }
                Err(PathFindError::TlcMinValue(tlc_min_value)) => {
                    low = tlc_min_value;
                }
                Err(other_error) => return Err(other_error),
            }
        }

        if let Some(route) = best_route_found {
            Ok((route, amount_for_best_route))
        } else {
            return Err(PathFindError::NoPathFound);
        }
    }

    fn find_max_routable_amount_on_path(
        &self,
        route: &[RouterHop],
        source: Pubkey,
        lower_bound: u128,
        upper_bound: u128,
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> (Vec<RouterHop>, u128) {
        if let Ok(res) = self.probe_max_capacity_for_route(
            source,
            upper_bound,
            route,
            max_fee_amount,
            payment_data,
        ) {
            return (res, upper_bound);
        }

        let mut best_route = route.to_vec();
        let mut best_amount = lower_bound;

        let mut low = lower_bound + 1;
        let mut high = upper_bound.saturating_sub(1);

        while low <= high {
            let mid = low + (high - low) / 2;
            if let Ok(res) =
                self.probe_max_capacity_for_route(source, mid, route, max_fee_amount, payment_data)
            {
                best_amount = mid;
                best_route = res;
                low = mid + 1;
            } else {
                high = mid - 1;
            }
        }
        (best_route, best_amount)
    }

    fn probe_max_capacity_for_route(
        &self,
        source: Pubkey,
        amount: u128,
        route: &[RouterHop],
        max_fee_amount: Option<u128>,
        payment_data: &SendPaymentState,
    ) -> Result<std::vec::Vec<RouterHop>, PathFindError> {
        let route_tlc_expiry_limit = self.route_tlc_expiry_limit(payment_data.tlc_expiry_limit)?;
        self.inner_find_path(
            source,
            payment_data.target_pubkey,
            Some(amount),
            max_fee_amount,
            payment_data.udt_type_script.clone(),
            payment_data.final_tlc_expiry_delta,
            route_tlc_expiry_limit,
            &payment_data.hop_hints,
            &payment_data.channel_stats,
            payment_data.allow_mpp(),
            None,
            Some(route),
        )
    }

    fn build_router_from_path(
        &self,
        route: &Vec<RouterHop>,
        amount: u128,
        payment_data: &SendPaymentState,
        trampoline_payload: Option<Vec<u8>>,
        final_hop_expiry_delta_override: Option<u64>,
    ) -> Result<Vec<PaymentHopData>, PathFindError> {
        debug_assert!(!route.is_empty(), "Route hops should not be empty if Ok");

        let hash_algorithm = payment_data.hash_algorithm();
        let route_len = route.len();
        let now = now_timestamp_as_millis_u64();
        let mut hops_data = Vec::with_capacity(route.len() + 1);
        let last_expiry_delta =
            final_hop_expiry_delta_override.unwrap_or(payment_data.final_tlc_expiry_delta);

        // `RouterHop::incoming_tlc_expiry` and `last_expiry_delta` are relative expiry
        // budgets. `PaymentHopData::expiry` below is an absolute timestamp after adding `now`
        // and the privacy random delta. The largest base budget decides how much room is left
        // for the actual random delta while still honoring `tlc_expiry_limit` as a hard cap.
        let max_base_expiry_delta = route
            .iter()
            .map(|r| r.incoming_tlc_expiry)
            .chain(std::iter::once(last_expiry_delta))
            .max()
            .unwrap_or(last_expiry_delta);
        let max_random_expiry_delta = payment_data
            .tlc_expiry_limit
            .checked_sub(max_base_expiry_delta)
            .ok_or_else(|| {
                PathFindError::Overflow(format!(
                    "route base expiry {} exceeds tlc_expiry_limit {}",
                    max_base_expiry_delta, payment_data.tlc_expiry_limit
                ))
            })?;
        let max_payment_expiry = checked_add_u64(
            now,
            payment_data.tlc_expiry_limit,
            "payment tlc_expiry_limit",
        )?;
        let check_tlc_expiry_limit = |expiry: u64, context: &str| -> Result<(), PathFindError> {
            if expiry > max_payment_expiry {
                return Err(PathFindError::Overflow(format!(
                    "{} {} exceeds tlc_expiry_limit {} (max actual expiry {})",
                    context, expiry, payment_data.tlc_expiry_limit, max_payment_expiry
                )));
            }
            Ok(())
        };
        let mut rand_tlc_expiry_delta = self.rand_tlc_expiry_delta(route, max_random_expiry_delta);
        if let Some(max_expiry) = payment_data
            .trampoline_context
            .as_ref()
            .and_then(|context| context.max_outgoing_tlc_expiry)
        {
            if let Some(first_hop) = route.first() {
                let first_hop_base_expiry = now.saturating_add(first_hop.incoming_tlc_expiry);
                rand_tlc_expiry_delta =
                    rand_tlc_expiry_delta.min(max_expiry.saturating_sub(first_hop_base_expiry));
            }
        }

        for r in route {
            let expiry = checked_add_u64(now, r.incoming_tlc_expiry, "payment hop expiry")?;
            let expiry = checked_add_u64(
                expiry,
                rand_tlc_expiry_delta,
                "payment hop expiry random delta",
            )?;
            check_tlc_expiry_limit(expiry, "payment hop expiry")?;
            hops_data.push(PaymentHopData {
                amount: r.amount_received,
                next_hop: Some(r.target),
                hash_algorithm,
                expiry,
                funding_tx_hash: r.channel_outpoint.tx_hash().into(),
                ..Default::default()
            });
        }

        let (last_amount, payment_preimage, custom_records, trampoline_onion) =
            match trampoline_payload {
                Some(onion) => (amount, None, None, Some(onion)),
                None => (
                    amount,
                    payment_data.preimage,
                    payment_data.custom_records.clone(),
                    None,
                ),
            };

        let last_expiry = checked_add_u64(now, last_expiry_delta, "final payment hop expiry")?;
        let last_expiry = checked_add_u64(
            last_expiry,
            rand_tlc_expiry_delta,
            "final payment hop expiry random delta",
        )?;
        check_tlc_expiry_limit(last_expiry, "final payment hop expiry")?;

        let mut last_hop = PaymentHopData {
            amount: last_amount,
            hash_algorithm,
            expiry: last_expiry,
            payment_preimage,
            custom_records,
            ..Default::default()
        };
        if let Some(onion) = trampoline_onion {
            last_hop.set_trampoline_onion(onion);
        }
        hops_data.push(last_hop);
        if hops_data
            .iter()
            .filter_map(|x| x.next_hop)
            .collect::<HashSet<_>>()
            .len()
            != route_len
        {
            return Err(PathFindError::Other(
                "route contains duplicate nodes".to_string(),
            ));
        }
        // if is trampoline payment
        #[cfg(debug_assertions)]
        {
            if payment_data.use_trampoline_routing() {
                assert!(hops_data.len() >= 2);
                let len = hops_data.len();
                assert_eq!(hops_data[len - 2].amount, hops_data[len - 1].amount);
                assert!(hops_data.last().unwrap().trampoline_onion().is_some());
            }
        }
        Ok(hops_data)
    }

    fn is_node_support_mpp(&self, node: &Pubkey) -> bool {
        self.nodes
            .get(node)
            .map(|node_info| node_info.features.supports_basic_mpp())
            .unwrap_or(true)
    }

    fn min_rand_tlc_expiry_delta(&self) -> u64 {
        #[cfg(test)]
        if let Some(expiry_delta) = self.fixed_rand_expiry_delta {
            return expiry_delta;
        }
        DEFAULT_TLC_EXPIRY_DELTA
    }

    // Path finding runs before the actual random expiry delta is selected, so this helper is
    // intentionally a deterministic reserve, not the real random value. Reserving the minimum
    // possible random delta prevents path finding from choosing a route that already consumes the
    // whole `tlc_expiry_limit`. `build_router_from_path` still caps the actual random delta against
    // the selected route's remaining budget and performs the final absolute-expiry hard check.
    fn route_tlc_expiry_limit(&self, tlc_expiry_limit: u64) -> Result<u64, PathFindError> {
        let random_expiry_reserve = self.min_rand_tlc_expiry_delta();
        tlc_expiry_limit
            .checked_sub(random_expiry_reserve)
            .ok_or_else(|| {
                PathFindError::Overflow(format!(
                    "tlc_expiry_limit {} is too small for random expiry reserve {}",
                    tlc_expiry_limit, random_expiry_reserve
                ))
            })
    }

    fn rand_tlc_expiry_delta(&self, route: &[RouterHop], max_random_expiry_delta: u64) -> u64 {
        #[cfg(test)]
        if let Some(expiry_delta) = self.fixed_rand_expiry_delta {
            return expiry_delta;
        }
        // https://github.com/lightning/bolts/blob/master/07-routing-gossip.md#recommendations-for-routing
        // Add a small random tlc_expiry_delta to each hop for privacy reason.
        // This makes it harder for the intermediate nodes to infer their position in the route.
        let max_rand_expiry_num = MAX_PAYMENT_TLC_EXPIRY_LIMIT
            .saturating_sub(route.first().map(|r| r.incoming_tlc_expiry).unwrap_or(0))
            .min(max_random_expiry_delta)
            / DEFAULT_TLC_EXPIRY_DELTA;

        rng().random_range(1..max_rand_expiry_num.max(2)) * DEFAULT_TLC_EXPIRY_DELTA
    }

    // A helper function to evaluate whether an edge should be added to the heap of nodes to visit.
    // We will check the accumulated probability of this edge to be a successful payment, and evaluate
    // the distance from the source node to the final payee. If the distance is shorter than the current
    // distance, we will update the distance and add the node to the heap.
    // This should be called after some sanity checks on the edge, e.g. the amount to send
    // is less than the capacity and the expiry is less than the limit.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn eval_and_update(
        &self,
        // The channel outpoint of the edge.
        channel_outpoint: &OutPoint,
        // The capacity of the channel.
        channel_capacity: u128,
        // The tlc min value of the channel.
        tlc_min_value: u128,
        // The source node of the edge.
        from: Pubkey,
        // The target node of the edge.
        target: Pubkey,
        // The amount that the source node will send to the target node.
        next_hop_received_amount: u128,
        // The amount that the source node will receive from forwarding `amount_to_send` to the target.
        fee: u128,
        // The TLC expiry for the TLC that the target node will receive.
        incoming_tlc_expiry: u64,
        // The difference in TLC expiry between the TLC that the source node will receive
        // and the TLC that the target node will receive.
        tlc_expiry_delta: u64,
        // The probability of a successful payment from current target to the final payee.
        cur_probability: f64,
        // The weight accumulated from the payment path from current target to the final payee.
        cur_weight: u128,
        // The pending channel count
        cur_pending_count: usize,
        // The distances from nodes to the final payee.
        distances: &mut HashMap<Pubkey, NodeHeapElement>,
        // The priority queue of nodes to be visited (sorted by distance and probability).
        nodes_heap: &mut NodeHeap,
        channel_stats: &GraphChannelStat,
    ) {
        let probability = cur_probability
            * self.history.eval_probability(
                from,
                target,
                channel_outpoint,
                next_hop_received_amount,
                channel_capacity,
            );

        if probability < DEFAULT_MIN_PROBABILITY {
            debug!("probability is too low: {:?}", probability);
            return;
        }

        let Some(pending_count) = channel_stats
            .get_channel_count(channel_outpoint)
            .checked_add(cur_pending_count)
        else {
            debug!("pending_count overflow while evaluating path edge");
            return;
        };

        // Apply pending-count decay only to the routing distance so busy channels are
        // deprioritized when alternatives exist without pruning the last available path.
        let effective_probability = if pending_count > 0 {
            let exponent = pending_count.min(MAX_PENDING_COUNT_PENALTY_EXPONENT as usize) as i32;
            probability * PENDING_COUNT_PROBABILITY_DECAY.powi(exponent)
        } else {
            probability
        };

        let agg_weight = match self.edge_weight(next_hop_received_amount, fee, tlc_expiry_delta) {
            Ok(weight) => weight,
            Err(err) => {
                debug!("edge weight overflow while evaluating path edge: {}", err);
                return;
            }
        };
        let Some(weight) = cur_weight.checked_add(agg_weight) else {
            debug!("path weight overflow while evaluating path edge");
            return;
        };

        let distance =
            match self.calculate_distance_based_probability(effective_probability, weight) {
                Ok(distance) => distance,
                Err(err) => {
                    debug!("distance overflow while evaluating path edge: {}", err);
                    return;
                }
            };

        if let Some(node) = distances.get(&from) {
            if distance >= node.distance {
                return;
            }
        }

        let node = NodeHeapElement {
            node_id: from,
            weight,
            distance,
            tlc_min_value,
            probability,
            pending_count,
            fee_charged: fee,
            // already checked in caller
            amount_to_send: next_hop_received_amount + fee,

            // already checked in caller
            incoming_tlc_expiry: incoming_tlc_expiry + tlc_expiry_delta,
            next_hop: Some(RouterHop {
                target,
                channel_outpoint: channel_outpoint.clone(),
                // Here we need to use the amount accumulated so far (i.e. with the fees in current hop)
                // because the fee here is for the receiving node to forward the amount to the next node.
                // So the total amount in AddTlc packet should include the fee.
                amount_received: next_hop_received_amount,
                // We need to use cur_hop.incoming_tlc_expiry instead of incoming_tlc_expiry here
                // because we need the expiry for the AddTlc packet sent from source to target.
                // cur_hop.incoming_tlc_expiry is the expiry time for the TLC that is going to be
                // received by the target, while incoming_tlc_expiry is the expiry time for the TLC
                // that is going to be received by the source.
                incoming_tlc_expiry,
            }),
        };
        distances.insert(node.node_id, node.clone());
        nodes_heap.push_or_fix(node);
    }

    // the algorithm works from target-to-source to find the shortest path
    #[allow(clippy::too_many_arguments)]
    pub fn find_path(
        &self,
        source: Pubkey,
        target: Pubkey,
        amount: Option<u128>,
        max_fee_amount: Option<u128>,
        udt_type_script: Option<Script>,
        final_tlc_expiry: u64,
        tlc_expiry_limit: u64,
        allow_self: bool,
        hop_hints: &[HopHint],
        channel_stats: &GraphChannelStat,
        allow_mpp: bool,
    ) -> Result<Vec<RouterHop>, PathFindError> {
        #[cfg(all(test, not(target_arch = "wasm32")))]
        FIND_PATH_CALL_COUNT_FOR_TESTS.fetch_add(1, Ordering::SeqCst);

        debug!(
            "begin find_path from {:?} to {:?} amount: {:?} allow_mpp: {}",
            source, target, amount, allow_mpp
        );

        let route_to_self = source == target;

        if let Some(amount) = amount {
            if amount == 0 {
                return Err(PathFindError::Amount(
                    "amount must be greater than 0".to_string(),
                ));
            }

            if amount.checked_add(max_fee_amount.unwrap_or(0)).is_none() {
                return Err(PathFindError::Amount(format!(
                    "amount {} + max_fee_amount {} overflow",
                    amount,
                    max_fee_amount.unwrap_or(0)
                )));
            }
        }

        if source == target && !allow_self {
            return Err(PathFindError::FeatureNotEnabled(
                "allow_self_payment is not enable, can not pay self".to_string(),
            ));
        }

        if allow_mpp && !self.is_node_support_mpp(&target) {
            return Err(PathFindError::FeatureNotEnabled(
                "MPP is not supported by the target node".to_string(),
            ));
        }

        if route_to_self {
            let check_amount = amount.unwrap_or(0);
            let direct_channels = self.adjust_target_for_route_self(
                source,
                check_amount,
                final_tlc_expiry,
                &udt_type_script,
                tlc_expiry_limit,
                channel_stats,
                allow_mpp,
            );
            for (edge, new_target, expiry_delta, fee) in direct_channels {
                let final_tlc_expiry = final_tlc_expiry.saturating_add(expiry_delta);
                let next_amount = amount.map(|a| a.saturating_add(fee));
                let max_fee_amount = max_fee_amount.map(|x| x.saturating_sub(fee));
                if let Ok(res) = self.inner_find_path(
                    source,
                    new_target,
                    next_amount,
                    max_fee_amount,
                    udt_type_script.clone(),
                    final_tlc_expiry,
                    tlc_expiry_limit,
                    &[],
                    channel_stats,
                    allow_mpp,
                    Some(edge),
                    None,
                ) {
                    return Ok(res);
                }
            }
            return Err(PathFindError::NoPathFound);
        } else {
            self.inner_find_path(
                source,
                target,
                amount,
                max_fee_amount,
                udt_type_script.clone(),
                final_tlc_expiry,
                tlc_expiry_limit,
                hop_hints,
                channel_stats,
                allow_mpp,
                None,
                None,
            )
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn process_max_capacity_edge(
        &self,
        cur_hop: &NodeHeapElement,
        from: Pubkey,
        is_source: bool,
        channel_info: &ChannelInfo,
        channel_update: &ChannelUpdateInfo,
        tlc_expiry_limit: u64,
        distances: &mut HashMap<Pubkey, NodeHeapElement>,
        nodes_heap: &mut NodeHeap,
    ) -> bool {
        if !channel_update.enabled {
            return false;
        }

        let expiry_delta = if is_source {
            0
        } else {
            channel_update.tlc_expiry_delta
        };
        let incoming_tlc_expiry = cur_hop.incoming_tlc_expiry.saturating_add(expiry_delta);
        if incoming_tlc_expiry > tlc_expiry_limit {
            return false;
        }

        let cur_capacity = cur_hop.weight;
        let edge_capacity = channel_info.capacity;
        let new_capacity = cur_capacity.min(edge_capacity);
        let old_capacity = distances.get(&from).map(|n| n.weight).unwrap_or(0);

        if new_capacity > old_capacity {
            let new_node = NodeHeapElement {
                node_id: from,
                weight: new_capacity,
                distance: u128::MAX - new_capacity,
                amount_to_send: new_capacity,
                tlc_min_value: 0,
                incoming_tlc_expiry,
                fee_charged: 0,
                probability: 1.0,
                pending_count: 0,
                next_hop: Some(RouterHop {
                    target: cur_hop.node_id,
                    channel_outpoint: channel_info.out_point().clone(),
                    amount_received: new_capacity,
                    incoming_tlc_expiry,
                }),
            };
            distances.insert(from, new_node.clone());
            nodes_heap.push(new_node);
        }
        true
    }

    // the algorithm works from target-to-source to find the shortest path
    // assume thers is no cycle from source node to target node,
    // since we already use `adjust_target_for_route_self` to adjust target
    #[allow(clippy::too_many_arguments)]
    fn inner_find_path(
        &self,
        source: Pubkey,
        target: Pubkey,
        amount: Option<u128>,
        max_fee_amount: Option<u128>,
        udt_type_script: Option<Script>,
        final_tlc_expiry_delta: u64,
        tlc_expiry_limit: u64,
        hop_hints: &[HopHint],
        channel_stats: &GraphChannelStat,
        allow_mpp: bool,
        last_edge: Option<RouterHop>,
        route: Option<&[RouterHop]>,
    ) -> Result<Vec<RouterHop>, PathFindError> {
        debug!(
            "begin inner_find_path from {:?} to {:?} amount: {:?} max_fee: {:?}",
            source, target, amount, max_fee_amount
        );
        let started_time = crate::time::Instant::now();
        let nodes_len = self.nodes.len();
        let route_to_self = source == target;

        let mut result = vec![];
        let mut nodes_visited = 0;
        let mut edges_expanded = 0;
        let mut nodes_heap = NodeHeap::new(nodes_len);
        let mut distances = HashMap::<Pubkey, NodeHeapElement>::new();

        let expiry = final_tlc_expiry_delta;
        let is_max_capacity_search = amount.is_none();
        let search_amount = amount.unwrap_or(0);

        if !route_to_self && !is_max_capacity_search {
            // The calculation of probability and distance requires a capacity of the channel.
            // We don't know the capacity of the channels in the hop hints. We just assume that the capacity
            // of these channels is sufficiently large.
            let sufficiently_large_capacity = u128::MAX;

            // Unknown hints may be private hops. A known channel is used only when
            // the hinted peer is on it, the asset matches, and it is not already a
            // public edge.
            let filtered_hints = hop_hints.iter().filter(|hint| {
                if channel_stats.slots_full(hint.pubkey, &hint.channel_outpoint) {
                    return false;
                }
                let Some(channel_info) = self.get_channel(&hint.channel_outpoint) else {
                    return true;
                };
                let (outbound, update) =
                    self.get_outbound_channel_info_and_update(&hint.channel_outpoint, hint.pubkey);
                outbound.is_some()
                    && channel_info.udt_type_script == udt_type_script
                    && !update.is_some_and(|update| update.enabled)
            });

            for hint in filtered_hints {
                if channel_stats.blocks_channel(&hint.channel_outpoint) {
                    continue;
                }
                // Say we have a payment path A -- channel 1 --> B -- channel 2 --> C.
                // For now, all the fees that B will receive are calculated based on the fee rate B sets in channel 1.
                // We didn't use the outbound fees for B in channel 2 at all. This is different from lnd,
                // which calculates both the inbound fees in channel 1 and the outbound fees in channel 2.
                // For now, we set the fees to be 0. We may need to change this in the future.
                let fee = calculate_tlc_forward_fee(search_amount, hint.fee_rate as u128).map_err(
                    |err| {
                        PathFindError::Overflow(format!(
                            "calculate_tlc_forward_fee error: {:?}",
                            err
                        ))
                    },
                )?;
                let incoming_tlc_expiry =
                    expiry
                        .checked_add(hint.tlc_expiry_delta)
                        .ok_or_else(|| {
                            PathFindError::Overflow(format!(
                                "hop hint tlc_expiry_delta overflow: final_tlc_expiry_delta {} + hop_hint_tlc_expiry_delta {}",
                                expiry, hint.tlc_expiry_delta
                            ))
                        })?;
                if incoming_tlc_expiry > tlc_expiry_limit {
                    debug!(
                        "skip hop hint because incoming tlc expiry {} exceeds limit {}: {:?}",
                        incoming_tlc_expiry, tlc_expiry_limit, hint
                    );
                    continue;
                }

                // hop hint is only used for private channels, we assume there is no tlc_min_value limit
                let tlc_min_val = 0;
                self.eval_and_update(
                    &hint.channel_outpoint,
                    sufficiently_large_capacity,
                    tlc_min_val,
                    hint.pubkey,
                    target,
                    search_amount,
                    fee,
                    expiry,
                    hint.tlc_expiry_delta,
                    1.0,
                    0,
                    0,
                    &mut distances,
                    &mut nodes_heap,
                    channel_stats,
                );
            }
        }
        debug_assert!(source != target || route.is_some());

        // initialize the target node
        nodes_heap.push(NodeHeapElement {
            node_id: target,
            tlc_min_value: 0,
            weight: if is_max_capacity_search { u128::MAX } else { 0 },
            distance: 0,
            amount_to_send: if is_max_capacity_search {
                u128::MAX
            } else {
                search_amount
            },
            fee_charged: 0,
            probability: 1.0,
            next_hop: None,
            incoming_tlc_expiry: expiry,
            pending_count: 0,
        });

        let route_map = route.map(|r| {
            r.iter()
                .enumerate()
                .filter_map(|(idx, hop)| {
                    let from = if idx == 0 { source } else { r[idx - 1].target };
                    let (channel_info, channel_update) =
                        self.get_outbound_channel_info_and_update(&hop.channel_outpoint, from);

                    if let (Some(channel_info), Some(channel_update)) =
                        (channel_info, channel_update)
                    {
                        Some((hop.target, (from, hop.target, channel_info, channel_update)))
                    } else {
                        None
                    }
                })
                .collect::<HashMap<_, _>>()
        });

        while let Some(cur_hop) = nodes_heap.pop() {
            nodes_visited += 1;

            if cur_hop.node_id == source {
                break;
            }

            let edges = match route_map {
                Some(ref map) => map
                    .get(&cur_hop.node_id)
                    .map(|info| vec![*info])
                    .unwrap_or_default(),
                None => self.get_node_inbounds(cur_hop.node_id).collect(),
            };
            for (from, to, channel_info, channel_update) in edges {
                if channel_stats.blocks_channel(channel_info.out_point())
                    || channel_stats.slots_full(from, channel_info.out_point())
                {
                    continue;
                }
                let is_source = from == source;
                if allow_mpp && !self.is_node_support_mpp(&from) {
                    continue;
                }

                debug_assert_eq!(to, cur_hop.node_id);
                if &udt_type_script != channel_info.udt_type_script() {
                    if tracing::enabled!(tracing::Level::TRACE)
                        && udt_type_script.is_some()
                        && channel_info.udt_type_script().is_some()
                    {
                        // Common errors that channel and payment uses different UDT type scripts
                        trace!("skip channel because of different UDT type scripts: payment: {:?}, channel: {:?}", udt_type_script, channel_info.udt_type_script());
                    }
                    continue;
                }

                if let Some(last_edge) = &last_edge {
                    if &last_edge.channel_outpoint == channel_info.out_point() {
                        continue;
                    }
                }

                edges_expanded += 1;
                if is_max_capacity_search {
                    self.process_max_capacity_edge(
                        &cur_hop,
                        from,
                        is_source,
                        channel_info,
                        channel_update,
                        tlc_expiry_limit,
                        &mut distances,
                        &mut nodes_heap,
                    );
                    continue;
                }

                let next_hop_received_amount = cur_hop.amount_to_send;
                let fee = if is_source {
                    0
                } else {
                    match calculate_tlc_forward_fee(
                        next_hop_received_amount,
                        channel_update.fee_rate as u128,
                    ) {
                        Ok(fee) => fee,
                        // skip this edge if the fee calculation fails
                        Err(_) => {
                            continue;
                        }
                    }
                };

                let amount_to_send =
                    next_hop_received_amount.checked_add(fee).ok_or_else(|| {
                        PathFindError::Overflow(format!(
                            "amount_to_send overflow: next_hop_received_amount {} + fee {}",
                            next_hop_received_amount, fee
                        ))
                    })?;

                let expiry_delta = if is_source {
                    0
                } else {
                    channel_update.tlc_expiry_delta
                };

                let incoming_tlc_expiry = cur_hop
                    .incoming_tlc_expiry
                    .checked_add(expiry_delta)
                    .ok_or_else(|| {
                        PathFindError::Overflow(format!(
                            "incoming_tlc_expiry overflow: {} + {}",
                            cur_hop.incoming_tlc_expiry, expiry_delta
                        ))
                    })?;

                let send_node = channel_info
                    .get_send_node(from)
                    .expect("send_node should exist");

                let tlc_min_value = channel_update.tlc_minimum_value;
                if !self.check_channel_amount_and_expiry(
                    amount_to_send,
                    channel_info,
                    channel_update,
                    incoming_tlc_expiry,
                    tlc_expiry_limit,
                    send_node,
                    channel_stats,
                    allow_mpp,
                ) {
                    continue;
                }

                // if the amount to send is greater than the amount we have, skip this edge
                if let Some(max_fee_amount) = max_fee_amount {
                    if let Some(amount) = amount {
                        let max_amount_with_fee =
                            amount.checked_add(max_fee_amount).ok_or_else(|| {
                                PathFindError::Overflow(format!(
                                    "payment amount with max fee overflows: {} + {}",
                                    amount, max_fee_amount
                                ))
                            })?;
                        if amount_to_send > max_amount_with_fee {
                            debug!(
                                "amount_to_send: {:?} is greater than sum_amount sum_amount: {:?}",
                                amount_to_send, max_amount_with_fee
                            );
                            continue;
                        }
                    }
                }

                self.eval_and_update(
                    channel_info.out_point(),
                    channel_info.capacity(),
                    tlc_min_value,
                    from,
                    to,
                    next_hop_received_amount,
                    fee,
                    cur_hop.incoming_tlc_expiry,
                    expiry_delta,
                    cur_hop.probability,
                    cur_hop.weight,
                    cur_hop.pending_count,
                    &mut distances,
                    &mut nodes_heap,
                    channel_stats,
                );
            }
        }

        let mut current = source;
        let mut max_min_tlc_value = 0;
        while let Some(elem) = distances.remove(&current) {
            let edge = elem.next_hop.expect("next_hop is none");
            if elem.amount_to_send < elem.tlc_min_value {
                max_min_tlc_value = max_min_tlc_value.max(elem.tlc_min_value);
            }
            current = edge.target;
            result.push(edge);
            if current == target {
                break;
            }
        }

        if result.is_empty() || current != target {
            error!(
                "no path found from {:?} to {:?} for amount: {:?} max_fee_amount: {:?}",
                source, target, amount, max_fee_amount
            );
            debug!(
                "get_route failed: nodes visited: {}, edges expanded: {}, time: {:?}",
                nodes_visited,
                edges_expanded,
                started_time.elapsed(),
            );
            return Err(PathFindError::NoPathFound);
        }
        if let Some(edge) = last_edge {
            result.push(edge)
        }

        // check the router meets tlc_min_val requirements, otherwise return proper error
        // only do this for mpp payments, because for single payment we already checked the amount
        if allow_mpp && max_min_tlc_value > 0 {
            return Err(PathFindError::TlcMinValue(max_min_tlc_value));
        }

        debug!(
            "get_route: nodes visited: {}, edges expanded: {}, time: {:?} \nresult: {:?}",
            nodes_visited,
            edges_expanded,
            started_time.elapsed(),
            result
        );
        Ok(result)
    }

    // to resolve the scenario of network with cycle, we use the original `source` node as target,
    // trying to find a new target which has direct channel to `source` node, then the find_path
    // algorithm can work well to assume the network don't contains a cycle.
    // This may makes the result of find_path is not a global optimized path.
    #[allow(clippy::too_many_arguments)]
    fn adjust_target_for_route_self(
        &self,
        source: Pubkey,
        amount: u128,
        expiry: u64,
        udt_type_script: &Option<Script>,
        tlc_expiry_limit: u64,
        channel_stats: &GraphChannelStat,
        allow_mpp: bool,
    ) -> Vec<(RouterHop, Pubkey, u64, u128)> {
        self.get_node_inbounds(source)
            .filter(|(from, _, channel_info, channel_update)| {
                !channel_stats.blocks_channel(channel_info.out_point())
                    && udt_type_script == channel_info.udt_type_script()
                    && !channel_stats.slots_full(*from, channel_info.out_point())
                    && self.check_channel_amount_and_expiry(
                        amount,
                        channel_info,
                        channel_update,
                        channel_update.tlc_expiry_delta,
                        tlc_expiry_limit,
                        channel_info
                            .get_send_node(*from)
                            .expect("send_node should exist"),
                        channel_stats,
                        allow_mpp,
                    )
                    && (!allow_mpp || self.is_node_support_mpp(from))
            })
            .map(|(from, _, channel_info, channel_update)| {
                let last_edge = RouterHop {
                    target: source,
                    channel_outpoint: channel_info.channel_outpoint.clone(),
                    amount_received: amount,
                    incoming_tlc_expiry: expiry,
                };
                (
                    last_edge,
                    from,
                    channel_update.tlc_expiry_delta,
                    // we have already checked the fee rate and amount in check_channel_amount_and_expiry
                    calculate_tlc_forward_fee(amount, channel_update.fee_rate as u128)
                        .expect("already checked"),
                )
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn check_channel_amount_and_expiry(
        &self,
        amount: u128,
        channel_info: &ChannelInfo,
        channel_update: &ChannelUpdateInfo,
        incoming_tlc_expiry: u64,
        tlc_expiry_limit: u64,
        sent_node: SentNode,
        channel_stats: &GraphChannelStat,
        allow_mpp: bool,
    ) -> bool {
        if calculate_tlc_forward_fee(amount, channel_update.fee_rate as u128).is_err() {
            return false;
        }

        if channel_update.tlc_expiry_delta > DEFAULT_TLC_EXPIRY_DELTA {
            return false;
        }

        if amount > channel_info.capacity() {
            return false;
        }
        // We are finding path for a amount range for mpp, we don't check the tlc_minimum_value here,
        // but return proper error after the path is found
        if amount < channel_update.tlc_minimum_value && !allow_mpp {
            return false;
        }

        let sent_amount =
            channel_stats.get_channel_sent_amount(channel_info.out_point(), sent_node);

        if amount > channel_info.capacity().saturating_sub(sent_amount) {
            return false;
        }

        // If we already know the balance of the channel, check if we can send the amount.
        if let Some(balance) = channel_update.outbound_liquidity {
            debug_assert!(
                balance >= sent_amount,
                "balance {} is less than sent amount {}",
                balance,
                sent_amount
            );
            if amount > balance.saturating_sub(sent_amount) {
                return false;
            }
        }

        if incoming_tlc_expiry > tlc_expiry_limit {
            return false;
        }
        true
    }

    // Larger fee and htlc_expiry_delta makes edge_weight large,
    // which reduce the probability of choosing this edge,
    fn edge_weight(
        &self,
        amount: u128,
        fee: u128,
        htlc_expiry_delta: u64,
    ) -> Result<u128, PathFindError> {
        // The factor is currently a fixed value, but might be configurable in the future,
        // lock 1% of amount with default tlc expiry delta.
        let risk_factor: f64 = 0.01;
        let time_lock_penalty = checked_f64_to_u128(
            amount as f64
                * (risk_factor * (htlc_expiry_delta as f64 / DEFAULT_TLC_EXPIRY_DELTA as f64)),
            "edge timelock penalty",
        )?;
        Ok(checked_add_u128(fee, time_lock_penalty, "edge weight")?)
    }

    pub(crate) fn calculate_distance_based_probability(
        &self,
        probability: f64,
        weight: u128,
    ) -> Result<u128, PathFindError> {
        debug_assert!(probability > 0.0);
        if !probability.is_finite() || probability <= 0.0 {
            return Err(PathFindError::Overflow(format!(
                "path probability is invalid: {}",
                probability
            )));
        }
        // FIXME: set this to configurable parameters
        let time_pref = 0.9_f64;
        let default_attempt_cost = 100_f64;
        let penalty = default_attempt_cost * (1.0 / (0.5 - time_pref / 2.0) - 1.0);
        let distance_penalty = checked_f64_to_u128(penalty / probability, "path distance penalty")?;

        Ok(checked_add_u128(weight, distance_penalty, "path distance")?)
    }

    // This function is used to build the path from the specified path
    // if there are multiple channels between the same two nodes and channel is not specified,
    // we still try to select the best channel based on the channel's capacity and fee rate,
    // there difference is that we don't need to use a aggregated distance which is used
    // in the path finding algorithm, because we assume all the nodes in the path are
    // already selected, and we only need to find the best channel for each hop.
    pub(crate) fn build_path(
        &self,
        source: Pubkey,
        command: BuildRouterCommand,
    ) -> Result<Vec<RouterHop>, PathFindError> {
        let BuildRouterCommand {
            hops_info: mut router_hops,
            amount,
            final_tlc_expiry_delta,
            udt_type_script,
        } = command;
        router_hops.reverse();

        let mut path = vec![];
        // If not set, the minimum routable amount `1` is used
        let mut agg_amount = amount.unwrap_or(1);
        if agg_amount == 0 {
            return Err(PathFindError::Amount(
                "amount must be greater than 0".to_string(),
            ));
        }

        let mut agg_tlc_expiry = final_tlc_expiry_delta.unwrap_or(DEFAULT_FINAL_TLC_EXPIRY_DELTA);
        for (idx, cur_hop) in router_hops.iter().enumerate() {
            let prev_hop_pubkey = router_hops.get(idx + 1).map(|h| h.pubkey).unwrap_or(source);

            let mut found = None;
            for (from, to, channel_info, channel_update) in self.get_node_inbounds(cur_hop.pubkey) {
                if from != prev_hop_pubkey {
                    continue;
                }
                if &udt_type_script != channel_info.udt_type_script() {
                    continue;
                }

                // if specified channel outpoint is not empty, we will only use the specified channel
                let channel_outpoint = channel_info.out_point().clone();
                if cur_hop
                    .channel_outpoint
                    .clone()
                    .unwrap_or(channel_outpoint.clone())
                    != channel_outpoint
                {
                    continue;
                }

                let is_initial = from == source;
                let fee = if is_initial {
                    0
                } else {
                    calculate_tlc_forward_fee(agg_amount, channel_update.fee_rate as u128).map_err(
                        |err| {
                            PathFindError::Overflow(format!(
                                "calculate_tlc_forward_fee error: {:?}",
                                err
                            ))
                        },
                    )?
                };
                let amount_to_send =
                    checked_add_u128(agg_amount, fee, "build_router amount_to_send")?;
                if amount_to_send > channel_info.capacity() {
                    continue;
                }
                if let Some(balance) = channel_update.outbound_liquidity {
                    if amount_to_send > balance {
                        continue;
                    }
                }

                let expiry_delta = if is_initial {
                    0
                } else {
                    channel_update.tlc_expiry_delta
                };

                let current_incoming_tlc_expiry = checked_add_u64(
                    agg_tlc_expiry,
                    expiry_delta,
                    "build_router incoming_tlc_expiry",
                )?;
                let probability = if cur_hop.channel_outpoint.is_some() {
                    // If the channel outpoint is specified, we will assume that the channel is routable
                    // it's user's responsibility to ensure that the channel is routable.
                    1.0
                } else {
                    self.history.eval_probability(
                        from,
                        to,
                        &channel_outpoint,
                        amount_to_send,
                        channel_info.capacity(),
                    )
                };

                // we don't skip the edge if the probability is too low for build with router
                // but we can still find a optimised path if there are multiple channels
                let probability = probability.max(DEFAULT_MIN_PROBABILITY);

                debug!(
                    "probability: {} for channel_outpoint: {:?} from: {:?} => to: {:?}",
                    probability, channel_outpoint, from, to
                );

                let weight = self.edge_weight(amount_to_send, fee, current_incoming_tlc_expiry)?;
                let distance = self.calculate_distance_based_probability(probability, weight)?;

                if let Some((old_distance, _fee, _edge)) = &found {
                    if distance >= *old_distance {
                        continue;
                    }
                }
                found = Some((
                    distance,
                    fee,
                    RouterHop {
                        target: to,
                        channel_outpoint: channel_info.channel_outpoint.clone(),
                        amount_received: agg_amount,
                        incoming_tlc_expiry: agg_tlc_expiry,
                    },
                ));
            }
            if let Some((_, fee, edge)) = found {
                agg_tlc_expiry = checked_add_u64(
                    agg_tlc_expiry,
                    edge.incoming_tlc_expiry,
                    "build_router aggregate tlc_expiry",
                )?;
                agg_amount =
                    checked_add_u128(edge.amount_received, fee, "build_router aggregate amount")?;
                path.push(edge.clone());
            } else {
                return Err(PathFindError::NoPathFound);
            }
        }
        path.reverse();
        Ok(path)
    }
}

pub trait NetworkGraphStateStore {
    fn get_payment_session(
        &self,
        payment_hash: impl Into<PaymentSessionKey>,
    ) -> Option<PaymentSession>;
    /// Returns the payment status stored in the session record without recomputing it from
    /// separately persisted attempts.
    fn get_persisted_payment_status(
        &self,
        payment_hash: impl Into<PaymentSessionKey>,
    ) -> Option<PaymentStatus>;
    fn get_all_payment_sessions(&self) -> Vec<PaymentSession>;
    /// Payment hashes with attempt-channel wake-up entries, including final
    /// attempts whose channel work may not have completed. Reads only index keys.
    fn get_payment_hashes_with_channel_index(&self) -> HashSet<Hash256>;
    /// Repair legacy route-index aliases and retire completed recovery keys at startup.
    /// Reads only indexed payments; returns their hashes for result/upstream recovery.
    fn reconcile_attempts_channel_index(&self) -> HashSet<PaymentSessionKey>;
    /// Returns list views with their resolved status; unindexed legacy failures do not probe channels.
    fn get_payment_sessions_with_status(&self, status: PaymentStatus) -> Vec<PaymentSession>;
    /// Get payment list views with resolved status and pagination support.
    /// `limit`: maximum number of results to return.
    /// `after`: if provided, start after this payment_hash (exclusive cursor).
    /// `status`: optional status filter.
    /// Returns (sessions, has_more) where has_more indicates if there are more results.
    fn get_payment_sessions_with_limit(
        &self,
        limit: usize,
        after: Option<Hash256>,
        status: Option<PaymentStatus>,
    ) -> Vec<PaymentSession>;
    fn insert_payment_session(&self, session: PaymentSession);
    /// Publish the current effective result without rewriting the session record.
    fn publish_payment_result(&self, payment_hash: impl Into<PaymentSessionKey>);
    fn insert_payment_history_result(
        &mut self,
        channel_outpoint: OutPoint,
        direction: Direction,
        result: TimedResult,
    );
    fn remove_channel_history(&mut self, channel_outpoint: &OutPoint);
    fn get_payment_history_results(&self) -> Vec<(OutPoint, Direction, TimedResult)>;
    fn get_attempt(
        &self,
        payment_hash: impl Into<PaymentSessionKey>,
        attempt_id: u64,
    ) -> Option<Attempt>;
    fn insert_attempt(&self, attempt: Attempt);
    fn get_attempts(&self, payment_hash: impl Into<PaymentSessionKey>) -> Vec<Attempt>;
    /// Deletes all attempts and their channel index entries for the given payment hash.
    fn delete_attempts(&self, payment_hash: impl Into<PaymentSessionKey>);
    /// Deletes unsettled attempts, retaining delivered value and its channel index.
    fn delete_unsettled_attempts(&self, payment_hash: impl Into<PaymentSessionKey>);
    /// Clears only the channel index entries for attempts, keeping the attempt records.
    fn clear_attempts_channel_index(&self, payment_hash: impl Into<PaymentSessionKey>);
    /// Returns attempts that should be woken by a ChannelReady scan.
    ///
    /// Retrying attempts are always returned. Created attempts are returned only
    /// when the channel state does not already own a matching TLC or queued AddTlc.
    fn get_pending_attempts_by_channel_outpoint(&self, channel_outpoint: &OutPoint)
        -> Vec<Attempt>;
    /// Saved JIT opens, queue, and channel reservations. `None` means nothing has been stored.
    fn get_jit_tracking(&self) -> Option<PersistedJit>;
    /// Replaces the saved JIT tracking snapshot.
    fn insert_jit_tracking(&self, tracking: PersistedJit);
    /// Saved persisted JIT registrations for one receiver peer.
    fn get_jit_registration(&self, peer: &Pubkey) -> Option<PersistedJitPeerRegistrations>;
    /// Saves persisted JIT registrations for one receiver peer.
    fn insert_jit_registration(&self, record: PersistedJitPeerRegistrations);
    /// Deletes persisted JIT registrations for one receiver peer.
    fn delete_jit_registration(&self, peer: &Pubkey);
    /// Lists all persisted JIT registration records.
    fn iter_jit_registrations(&self) -> Vec<PersistedJitPeerRegistrations>;
    /// Saved offline hold record for one incoming trampoline payment.
    fn get_jit_offline_hold(&self, payment_hash: &Hash256) -> Option<PersistedJitOfflineHold>;
    /// Saves an offline hold record for one incoming trampoline payment.
    fn insert_jit_offline_hold(&self, record: PersistedJitOfflineHold);
    /// Deletes an offline hold record for one incoming trampoline payment.
    fn delete_jit_offline_hold(&self, payment_hash: &Hash256);
    /// Lists all saved offline hold records.
    fn iter_jit_offline_holds(&self) -> Vec<PersistedJitOfflineHold>;
}

#[cfg(test)]
pub(crate) mod tests;
