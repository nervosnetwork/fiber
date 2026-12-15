use core::panic;
use secp256k1::SECP256K1;
use std::{
    cmp::max,
    collections::{HashMap, HashSet, VecDeque},
    marker::PhantomData,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::Duration,
};

use ckb_hash::blake2b_256;
use ckb_types::{
    core::{tx_pool::TxStatus, TransactionView},
    packed::OutPoint,
    prelude::Unpack,
};
use molecule::prelude::Entity;
use ractor::{
    call, call_t, concurrency::JoinHandle, Actor, ActorCell, ActorProcessingErr, ActorRef,
    ActorRuntime, MessagingErr, OutputPort, RpcReplyPort, SupervisionEvent,
};
use strum::AsRefStr;
use tentacle::{
    async_trait as tasync_trait,
    builder::MetaBuilder,
    bytes::Bytes,
    context::{ProtocolContext, ProtocolContextMutRef, SessionContext},
    multiaddr::Protocol,
    secio::PeerId,
    service::{ProtocolHandle, ProtocolMeta, ServiceAsyncControl, SessionType},
    traits::ServiceProtocol,
    SessionId,
};
use tokio::sync::oneshot;
use tokio_util::codec::length_delimited;
use tracing::{debug, error, info, trace, warn};

use crate::actors::log_actor_failed;
#[cfg(any(test, feature = "bench"))]
use crate::fiber::network::DEFAULT_CHAIN_ACTOR_TIMEOUT;
use crate::{
    ckb::{client::CkbChainClient, CkbChainMessage, GetTxResponse},
    fiber::network::MAX_SERVICE_PROTOCOAL_DATA_SIZE,
    now_timestamp_as_millis_u64, unwrap_or_return,
    utils::actor::ActorHandleLogGuard,
    Error,
};

use super::{
    config::DEFAULT_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS,
    gossip_policy::{
        ChannelUpdateLimitDecision, ChannelUpdateLimiter, ChannelUpdateLimiterKey,
        ChannelUpdateRateLimitConfig, GossipPolicyConfig, GossipPolicyState, GossipViolation,
    },
    network::{
        check_chain_hash, get_chain_hash, GossipMessageWithTarget, NetworkActorMessage,
        PeerChannelIndex, PeerDisconnectReason, PublicNetworkCommand, PublicNetworkEvent,
        GOSSIP_PROTOCOL_ID,
    },
    types::{
        BroadcastMessageQuery, BroadcastMessageQueryFlags, BroadcastMessageWithTimestamp,
        BroadcastMessagesFilter, BroadcastMessagesFilterResult, ChannelOnchainInfo,
        GetBroadcastMessages, GetBroadcastMessagesResult, GossipMessage, QueryBroadcastMessages,
        QueryBroadcastMessagesResult, MAX_NUM_OF_BROADCAST_MESSAGES,
    },
    FiberConfig,
};
use fiber_types::{
    BroadcastMessage, BroadcastMessageID, ChannelAnnouncement, ChannelUpdate, Cursor, Hash256,
    NodeAnnouncement, Pubkey, MAX_CHANNEL_ANNOUNCEMENT_BYTES, MAX_NODE_ANNOUNCEMENT_BYTES,
};

// The maximum duration drift between the broadcast message timestamp and latest cursor in store.
pub(crate) const MAX_MISSING_BROADCAST_MESSAGE_TIMESTAMP_DRIFT: Duration =
    Duration::from_secs(60 * 60 * 2);

// The duration to consider a broadcast message as stale. We will start to sync messages no older than
// this duration. The current value is two weeks.
pub(crate) const SOFT_BROADCAST_MESSAGES_CONSIDERED_STALE_DURATION: Duration =
    Duration::from_secs(60 * 60 * 24 * 14);

// The duration to delete a broadcast message from the store. The current value is four weeks.
pub(crate) const HARD_BROADCAST_MESSAGES_CONSIDERED_STALE_DURATION: Duration =
    Duration::from_secs(60 * 60 * 24 * 28);

// The interval to prune stale broadcast messages. The current value is one day.
const PRUNE_STALE_BROADCAST_MESSAGES_INTERVAL: Duration = Duration::from_secs(60 * 60 * 24);

const MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT: Duration = Duration::from_secs(60);
const MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS: u64 =
    MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT.as_millis() as u64;

pub(crate) const DEFAULT_NUM_OF_BROADCAST_MESSAGE: u16 = 100;
const MAX_INCOMPLETE_GOSSIP_MESSAGES_PER_PEER: usize = 1000;
const MAX_PENDING_GOSSIP_MESSAGES_PER_PEER: usize = 2000;
#[cfg(target_arch = "wasm32")]
const MAX_CONCURRENT_CA_VERIFICATION: usize = 5;
#[cfg(not(target_arch = "wasm32"))]
const MAX_CONCURRENT_CA_VERIFICATION: usize = 10;
const MAX_INCOMPLETE_GOSSIP_MESSAGES_TOTAL: usize = 10_000;
const MAX_PENDING_GOSSIP_MESSAGES_TOTAL: usize = 20_000;
const MAX_NUM_OF_ACTIVE_SYNCING_PEERS: usize = 3;
const ACTOR_HANDLE_WARN_THRESHOLD_MS: u64 = 15_000;
const MIN_NUM_OF_PASSIVE_SYNCING_PEERS: usize = 3;

const NUM_SIMULTANEOUS_GET_REQUESTS: usize = 1;
const MAX_DEPENDENCY_QUERY_ROUNDS: usize = 8;
const MAX_DEPENDENCY_QUERY_TASKS_PER_PEER: u8 = 3;
const DEPENDENCY_QUERY_RETRY_DELAY: Duration = Duration::from_secs(5);
#[cfg(test)]
const GET_REQUEST_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(not(test))]
const GET_REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

// The maximum number of concurrent query tasks to run. We will wait for query previous task to exit
// before start new query tasks. This is to avoid consuming to much bandwidth.
const MAX_NUM_CONCURRENT_QUERY_TASKS: usize = 10;

const QUERY_BROADCAST_MESSAGES_TIMEOUT: Duration = Duration::from_secs(20);
const UPDATE_PEER_FILTER_RETRY_DELAY: Duration = Duration::from_millis(500);
const DEFERRED_SYNC_CURSOR_RETRY_DELAY: Duration = Duration::from_millis(500);
#[cfg(test)]
const MAX_CONSECUTIVE_ACTIVE_SYNC_NO_PROGRESS: usize = 3;
#[cfg(not(test))]
const MAX_CONSECUTIVE_ACTIVE_SYNC_NO_PROGRESS: usize = 20;
#[cfg(test)]
const ACTIVE_SYNC_FAILURE_RETRY_DELAY: Duration = Duration::from_millis(200);
#[cfg(not(test))]
const ACTIVE_SYNC_FAILURE_RETRY_DELAY: Duration = Duration::from_secs(10);
const GOSSIP_INGRESS_PASSIVE: &str = "passive";
const GOSSIP_INGRESS_ACTIVE_GET: &str = "active_get";
const GOSSIP_INGRESS_QUERY: &str = "query";

#[cfg(all(feature = "metrics", not(target_arch = "wasm32")))]
#[path = "gossip_metrics.rs"]
mod metrics_impl;
#[cfg(not(all(feature = "metrics", not(target_arch = "wasm32"))))]
#[path = "gossip_metrics_noop.rs"]
mod metrics_impl;

use self::metrics_impl::{
    observe_active_sync_completion, observe_active_sync_finished, observe_active_sync_started,
    observe_active_sync_timeout, observe_applied_broadcast_message,
    observe_applied_propagation_latency, observe_dependency_query_request,
    observe_duplicate_broadcast_message, observe_gossip_received_bytes, observe_gossip_sent_bytes,
    observe_missing_dependency_message, observe_received_broadcast_messages,
    observe_received_propagation_latencies, observe_rejected_broadcast_message,
};

fn max_acceptable_gossip_message_timestamp() -> u64 {
    now_timestamp_as_millis_u64() + MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS
}

fn broadcast_message_type(message: &BroadcastMessage) -> &'static str {
    match message {
        BroadcastMessage::ChannelAnnouncement(_) => "channel_announcement",
        BroadcastMessage::ChannelUpdate(_) => "channel_update",
        BroadcastMessage::NodeAnnouncement(_) => "node_announcement",
    }
}

fn is_valid_broadcast_message_result_len(len: usize, requested_count: usize) -> bool {
    len <= requested_count && len <= MAX_NUM_OF_BROADCAST_MESSAGES as usize
}

fn is_valid_query_broadcast_messages_result(
    result: &QueryBroadcastMessagesResult,
    requested_count: usize,
) -> bool {
    if result.messages.len() > requested_count
        || result.missing_queries.len() > requested_count
        || result
            .messages
            .len()
            .saturating_add(result.missing_queries.len())
            > requested_count
    {
        return false;
    }

    result
        .missing_queries
        .iter()
        .all(|index| usize::from(*index) < requested_count)
}

fn filter_messages_with_returned_dependencies(
    dependency_results: &[BroadcastMessage],
    incomplete_messages: &[BroadcastMessage],
) -> Vec<BroadcastMessage> {
    let returned_channel_announcements = dependency_results
        .iter()
        .filter_map(|message| match message {
            BroadcastMessage::ChannelAnnouncement(channel_announcement) => {
                Some(channel_announcement.channel_outpoint.clone())
            }
            _ => None,
        })
        .collect::<HashSet<_>>();

    incomplete_messages
        .iter()
        .filter(|message| match message {
            BroadcastMessage::ChannelUpdate(channel_update) => {
                returned_channel_announcements.contains(&channel_update.channel_outpoint)
            }
            _ => true,
        })
        .cloned()
        .collect()
}

fn unresolved_dependency_messages(
    dependency_results: &[BroadcastMessage],
    incomplete_messages: &[BroadcastMessage],
) -> Vec<BroadcastMessage> {
    let resolved: HashSet<_> =
        filter_messages_with_returned_dependencies(dependency_results, incomplete_messages)
            .into_iter()
            .collect();
    incomplete_messages
        .iter()
        .filter(|message| !resolved.contains(*message))
        .cloned()
        .collect()
}

pub trait GossipMessageStore {
    /// The implementors should guarantee that the returned messages are sorted by timestamp in the ascending order.
    /// `limit` controls the maximum number of messages to return; 0 means no limit (return all).
    fn get_broadcast_messages(
        &self,
        after_cursor: &Cursor,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp>;

    /// The implementors should guarantee that the returned messages are sorted by timestamp in the descending order.
    fn get_broadcast_messages_reverse(
        &self,
        before_cursor: Option<&Cursor>,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp>;

    fn query_broadcast_messages<I: IntoIterator<Item = BroadcastMessageQuery>>(
        &self,
        queries: I,
    ) -> (Vec<BroadcastMessageWithTimestamp>, Vec<u16>) {
        let mut results = Vec::new();
        let mut missing = Vec::new();
        for (index, query) in queries.into_iter().enumerate() {
            if let Some(message) = self.query_broadcast_message(query) {
                results.push(message);
            } else {
                missing.push(index as u16);
            }
        }
        (results, missing)
    }

    fn query_broadcast_message(
        &self,
        query: BroadcastMessageQuery,
    ) -> Option<BroadcastMessageWithTimestamp> {
        match query.flags {
            BroadcastMessageQueryFlags::ChannelAnnouncement => self
                .get_latest_channel_announcement(&query.channel_outpoint)
                .map(|(timestamp, channel_announcement)| {
                    BroadcastMessageWithTimestamp::ChannelAnnouncement(
                        timestamp,
                        channel_announcement,
                    )
                }),
            BroadcastMessageQueryFlags::ChannelUpdateOfNode1 => self
                .get_latest_channel_update(&query.channel_outpoint, true)
                .map(BroadcastMessageWithTimestamp::ChannelUpdate),
            BroadcastMessageQueryFlags::ChannelUpdateOfNode2 => self
                .get_latest_channel_update(&query.channel_outpoint, false)
                .map(BroadcastMessageWithTimestamp::ChannelUpdate),

            BroadcastMessageQueryFlags::NodeAnnouncementNode1
            | BroadcastMessageQueryFlags::NodeAnnouncementNode2 => self
                .get_latest_channel_announcement(&query.channel_outpoint)
                .and_then(|(_, channel_announcement)| {
                    let node = if query.flags == BroadcastMessageQueryFlags::NodeAnnouncementNode1 {
                        &channel_announcement.node1_id
                    } else {
                        &channel_announcement.node2_id
                    };
                    self.get_latest_node_announcement(node)
                        .map(BroadcastMessageWithTimestamp::NodeAnnouncement)
                }),
        }
    }

    fn get_broadcast_message_with_cursor(
        &self,
        cursor: &Cursor,
    ) -> Option<BroadcastMessageWithTimestamp>;

    fn get_latest_broadcast_message_cursor(&self) -> Option<Cursor>;

    fn get_latest_channel_announcement_timestamp(&self, outpoint: &OutPoint) -> Option<u64>;

    fn get_latest_channel_update_timestamp(
        &self,
        outpoint: &OutPoint,
        is_node1: bool,
    ) -> Option<u64>;

    fn get_latest_node_announcement_timestamp(&self, pk: &Pubkey) -> Option<u64>;

    fn get_latest_channel_announcement(
        &self,
        outpoint: &OutPoint,
    ) -> Option<(u64, ChannelAnnouncement)> {
        self.get_latest_channel_announcement_timestamp(outpoint)
            .and_then(|timestamp| {
                 self.get_broadcast_message_with_cursor(&Cursor::new(
                    timestamp,
                    BroadcastMessageID::ChannelAnnouncement(outpoint.clone()),
                )).map(|message| match message {
                    BroadcastMessageWithTimestamp::ChannelAnnouncement(
                        _,
                        channel_announcement,
                    ) => (timestamp, channel_announcement),
                    _ => panic!(
                        "get_latest_channel_announcement returned non-ChannelAnnouncement message from db: channel outpoint {:?}, message {:?}", outpoint, message
                    ),
                })
            })
    }

    fn get_latest_channel_update(
        &self,
        outpoint: &OutPoint,
        is_node1: bool,
    ) -> Option<ChannelUpdate> {
        self.get_latest_channel_update_timestamp(outpoint, is_node1)
            .and_then(|timestamp| {
                 self.get_broadcast_message_with_cursor(&Cursor::new(
                    timestamp,
                    BroadcastMessageID::ChannelUpdate(outpoint.clone()),
                )).map(|message| match message {
                    BroadcastMessageWithTimestamp::ChannelUpdate(channel_update) => channel_update,
                    _ => panic!("get_latest_channel_update returned non-ChannelUpdate message from db: channel outpoint {:?}, is_node1 {:?}, message {:?}", outpoint, is_node1, message),
                })
            })
    }

    fn get_latest_node_announcement(&self, pk: &Pubkey) -> Option<NodeAnnouncement> {
        self.get_latest_node_announcement_timestamp(pk).and_then(|timestamp| {
            self.get_broadcast_message_with_cursor(&Cursor::new(
                timestamp,
                BroadcastMessageID::NodeAnnouncement(*pk),
            )).map(|message|
                    match message {
                    BroadcastMessageWithTimestamp::NodeAnnouncement(node_announcement) => node_announcement,
                    _ => panic!("get_latest_node_announcement returned non-NodeAnnouncement message from db: pk {:?}, message {:?}", pk, message),
                    }
                )
            }
        )
    }

    fn delete_broadcast_message(&self, cursor: &Cursor);

    fn save_channel_announcement(&self, timestamp: u64, channel_announcement: ChannelAnnouncement);

    fn save_channel_update(&self, channel_update: ChannelUpdate);

    fn save_node_announcement(&self, node_announcement: NodeAnnouncement);

    fn get_channel_timestamps_iter(&self) -> impl IntoIterator<Item = (OutPoint, [u64; 3])>;

    fn delete_channel_timestamps(&self, outpoint: &OutPoint);
}

fn is_remote_cursor_candidate<S: GossipMessageStore>(
    store: &S,
    local_pubkey: &Pubkey,
    message: &BroadcastMessageWithTimestamp,
) -> bool {
    match message {
        BroadcastMessageWithTimestamp::NodeAnnouncement(node_announcement) => {
            node_announcement.node_id != *local_pubkey
        }
        BroadcastMessageWithTimestamp::ChannelAnnouncement(_, channel_announcement) => {
            channel_announcement.node1_id != *local_pubkey
                && channel_announcement.node2_id != *local_pubkey
        }
        BroadcastMessageWithTimestamp::ChannelUpdate(channel_update) => store
            .get_latest_channel_announcement(&channel_update.channel_outpoint)
            .map(|(_, channel_announcement)| {
                channel_announcement.node1_id != *local_pubkey
                    && channel_announcement.node2_id != *local_pubkey
            })
            .unwrap_or(false),
    }
}

pub(crate) fn get_latest_startup_broadcast_message_cursor<S: GossipMessageStore>(
    store: &S,
    local_pubkey: Option<&Pubkey>,
) -> Cursor {
    match local_pubkey {
        Some(local_pubkey) => {
            // TODO: Support lazy load of broadcast messages, know we just add a limit to the query to avoid loading too many messages into memory.
            store
                .get_broadcast_messages_reverse(None, 100)
                .into_iter()
                .filter(|message| is_remote_cursor_candidate(store, local_pubkey, message))
                .map(|message| message.cursor())
                .next()
                .unwrap_or_default()
        }
        None => store
            .get_latest_broadcast_message_cursor()
            .unwrap_or_default(),
    }
}

// A batch of gossip messages has been added to the store since the last time
// we pulled new messages/messages are pushed to us.
#[derive(Clone, Debug)]
pub struct GossipMessageUpdates {
    pub messages: Vec<BroadcastMessageWithTimestamp>,
}

impl GossipMessageUpdates {
    pub fn new(messages: Vec<BroadcastMessageWithTimestamp>) -> Self {
        Self { messages }
    }

    /// Split store updates into gossip frames bounded by both byte size and message count.
    pub fn create_broadcast_messages_filter_results(
        &self,
        frame_limit: usize,
    ) -> Vec<BroadcastMessagesFilterResult> {
        let empty_size = GossipMessage::BroadcastMessagesFilterResult(
            BroadcastMessagesFilterResult::new(Vec::new()),
        )
        .to_molecule_bytes()
        .len();
        split_broadcast_messages_by_frame(
            self.messages.iter().cloned().map(Into::into),
            empty_size,
            frame_limit,
            usize::MAX,
        )
        .into_iter()
        .map(BroadcastMessagesFilterResult::new)
        .collect()
    }
}

fn split_broadcast_messages_by_frame(
    messages: impl IntoIterator<Item = BroadcastMessage>,
    empty_result_size: usize,
    frame_limit: usize,
    max_batches: usize,
) -> Vec<Vec<BroadcastMessage>> {
    // Callers may choose a smaller budget, but no result may exceed the wire limit.
    let frame_limit = frame_limit.min(MAX_SERVICE_PROTOCOAL_DATA_SIZE);
    let mut batches = Vec::new();
    let mut batch = Vec::new();
    let mut batch_size = empty_result_size;
    for message in messages {
        let Some(message_size) = broadcast_message_frame_size(&message) else {
            continue;
        };
        if empty_result_size + message_size > MAX_SERVICE_PROTOCOAL_DATA_SIZE {
            warn!(
                message_size,
                "Skipping broadcast message larger than a gossip frame"
            );
            continue;
        }
        if !batch.is_empty()
            && (batch.len() == MAX_NUM_OF_BROADCAST_MESSAGES as usize
                || batch_size + message_size > frame_limit)
        {
            batches.push(std::mem::take(&mut batch));
            if batches.len() == max_batches {
                return batches;
            }
            batch_size = empty_result_size;
        }
        batch.push(message);
        batch_size += message_size;
    }
    if !batch.is_empty() {
        batches.push(batch);
    }
    batches
}

fn outbound_batch_frame_limit(policy: &GossipPolicyState) -> usize {
    [
        policy.outbound_peer_delayed_byte_capacity(),
        policy.outbound_global_delayed_byte_capacity(),
    ]
    .into_iter()
    .flatten()
    .fold(MAX_SERVICE_PROTOCOAL_DATA_SIZE as u64, u64::min) as usize
}

fn broadcast_message_frame_size(message: &BroadcastMessage) -> Option<usize> {
    let encoded: fiber_types::gen::gossip::BroadcastMessage = message.clone().into();
    let encoded_len = encoded.as_slice().len();
    if matches!(message, BroadcastMessage::NodeAnnouncement(_))
        && encoded_len > MAX_NODE_ANNOUNCEMENT_BYTES
    {
        // Existing stores may already contain announcements accepted by older releases.
        // Never relay them to peers that would reject them under the new size limit.
        debug!(encoded_len, "Skipping oversized stored node announcement");
        return None;
    }
    if matches!(message, BroadcastMessage::ChannelAnnouncement(_))
        && encoded_len > MAX_CHANNEL_ANNOUNCEMENT_BYTES
    {
        debug!(
            encoded_len,
            "Skipping unqueryable stored channel announcement"
        );
        return None;
    }
    // Molecule's dynamic vector adds one four-byte offset per element.
    Some(encoded_len + std::mem::size_of::<u32>())
}

pub(crate) fn node_announcement_encoded_len(announcement: &NodeAnnouncement) -> usize {
    let encoded: fiber_types::gen::gossip::BroadcastMessage =
        BroadcastMessage::NodeAnnouncement(announcement.clone()).into();
    encoded.as_slice().len()
}

pub(crate) fn channel_announcement_encoded_len(announcement: &ChannelAnnouncement) -> usize {
    let encoded: fiber_types::gen::gossip::BroadcastMessage =
        BroadcastMessage::ChannelAnnouncement(announcement.clone()).into();
    encoded.as_slice().len()
}

fn bounded_get_broadcast_messages_result<S: GossipMessageStore>(
    id: u64,
    store: &S,
    after_cursor: &Cursor,
    count: usize,
    frame_limit: usize,
) -> GetBroadcastMessagesResult {
    let empty_size = GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
        id,
        messages: Vec::new(),
    })
    .to_molecule_bytes()
    .len();
    let mut cursor = after_cursor.clone();
    loop {
        let stored = store.get_broadcast_messages(&cursor, count);
        let Some(last_cursor) = stored.last().map(BroadcastMessageWithTimestamp::cursor) else {
            return GetBroadcastMessagesResult {
                id,
                messages: Vec::new(),
            };
        };
        let messages = split_broadcast_messages_by_frame(
            stored.into_iter().map(Into::into),
            empty_size,
            frame_limit,
            1,
        )
        .into_iter()
        .next()
        .unwrap_or_default();
        if !messages.is_empty() {
            return GetBroadcastMessagesResult { id, messages };
        }
        // An empty reply means end-of-store to the requester, not merely a row
        // too large for the GET envelope. Keep scanning until a sendable row.
        if last_cursor <= cursor {
            return GetBroadcastMessagesResult { id, messages };
        }
        cursor = last_cursor;
    }
}

fn bounded_query_broadcast_messages_result<S: GossipMessageStore>(
    id: u64,
    store: &S,
    queries: Vec<BroadcastMessageQuery>,
    frame_limit: usize,
) -> QueryBroadcastMessagesResult {
    // Reserve space for every index before adding results. Replacing one missing
    // index with a message then has a predictable effect on the encoded frame size.
    let all_missing: Vec<u16> = (0..queries.len()).map(|index| index as u16).collect();
    let mut frame_size =
        GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
            id,
            messages: Vec::new(),
            missing_queries: all_missing,
        })
        .to_molecule_bytes()
        .len();
    let mut messages = Vec::new();
    let mut missing_queries = Vec::new();

    for (index, query) in queries.into_iter().enumerate() {
        let Some(message) = store.query_broadcast_message(query).map(Into::into) else {
            missing_queries.push(index as u16);
            continue;
        };
        let Some(message_size) = broadcast_message_frame_size(&message) else {
            missing_queries.push(index as u16);
            continue;
        };
        let additional_size = message_size - std::mem::size_of::<u16>();
        let next_size = frame_size + additional_size;
        if next_size > MAX_SERVICE_PROTOCOAL_DATA_SIZE
            || (next_size > frame_limit && !messages.is_empty())
        {
            // The wire format has one response per request and no continuation marker.
            // Report an unsent result as missing so the requester can try another peer.
            missing_queries.push(index as u16);
            continue;
        }
        frame_size += additional_size;
        messages.push(message);
    }

    let result = QueryBroadcastMessagesResult {
        id,
        messages,
        missing_queries,
    };
    debug_assert_eq!(
        GossipMessage::QueryBroadcastMessagesResult(result.clone())
            .to_molecule_bytes()
            .len(),
        frame_size
    );
    result
}

/// New messages will be added to the store every now and then.
/// These messages are not guaranteed to be saved to the store in order.
/// This trait provides a way to subscribe to the updates of the gossip message store.
/// The subscriber will receive a batch of messages that are added to the store since the last time
/// we sent messages to the subscriber.
#[async_trait::async_trait]
pub trait SubscribableGossipMessageStore {
    type Subscription;
    type Error: std::error::Error;

    /// Initialize a subscription for gossip message updates, the receiver will receive a batch of
    /// messages that are added to the store since the last time we sent messages to the receiver.
    /// These messages are first processed by the converter. When it is unideal to send messages to
    /// the receiver the converter should return a None, otherwise it can return some message of type
    /// TReceiverMsg, which would then be sent to the receiver actor.
    /// The cursor here specifies the starting point of the subscription.
    /// If there are already some messages in the store that are newer than the cursor, the receiver
    /// will receive these messages immediately after the subscription is created.
    /// Note that the messages are not guaranteed to be sent in ascending order of timestamp,
    /// or in the order of logic dependency (e.g. ChannelAnnouncement is sent before ChannelUpdate).
    /// But we guarantee that the dependencies of the messages will eventually be sent out.
    /// Or if an message is sent to the receiver, all its dependencies are already saved to the store.
    /// We only make this weak guarantee because it simplifies the implementation a lot.
    /// The above weak guarantee is enough for two of the use cases of this subscription:
    /// 1. Sending newer gossip messages to peers via BroadcastMessageFilterResult.
    /// 2. Updating graph data structures (e.g. ChannelManager) with the latest gossip messages.
    /// For the first use case, all the messages are cached first, so we won't directly save a
    /// message without unmet dependencies to the store. For the second use case, we can always
    /// read their dependencies from the store.
    async fn subscribe<
        TReceiverMsg: ractor::Message,
        F: Fn(GossipMessageUpdates) -> Option<TReceiverMsg> + Send + 'static,
    >(
        &self,
        cursor: Cursor,
        receiver: ActorRef<TReceiverMsg>,
        converter: F,
    ) -> Result<Self::Subscription, Self::Error>;

    /// Update the subscription to the gossip message store updates. The subscription parameter is the
    /// return value of the subscribe function. The new cursor will be used to determine the
    /// starting point of the next batch of messages that will be sent to the receiver.
    async fn update_subscription(
        &self,
        subscription: &Self::Subscription,
        cursor: Cursor,
    ) -> Result<(), Self::Error>;

    // Unsubscribe from the gossip message store updates. The subscription parameter is the return value
    // of the subscribe function. After this function is called, the receiver will no longer
    // receive messages from the store.
    async fn unsubscribe(&self, subscription: &Self::Subscription) -> Result<(), Self::Error>;
}

#[derive(AsRefStr)]
pub(crate) enum GossipActorMessage {
    // The control for the service async control is received.
    ReceivedControl(ServiceAsyncControl),

    // Network events to be processed by this actor.
    PeerConnected(Pubkey, SessionContext),
    PeerDisconnected(Pubkey, SessionContext),

    // The function of TickNetworkMaintenance is to maintain the network state.
    // Currently it will do the following things:
    // 1. Check if we have sufficient number of peers to receive broadcasts. If not, send more BroadcastMessageFilter.
    // 2. Check if there are any pending broadcast message queries. If so, broadcast them to the network.
    TickNetworkMaintenance,

    // Some channels in the gossip store haven't been updated for a long time. We will prune all
    // messages older than the given u64 milliseconds timestamp.
    PruneStaleGossipMessages(u64),

    // The active syncing process is finished for a peer.
    ActiveSyncingFinished {
        peer: Pubkey,
        session_id: SessionId,
        sync_id: u64,
        cursor: Cursor,
    },
    // The active syncing process stopped before completion for a peer.
    ActiveSyncingAborted {
        peer: Pubkey,
        session_id: SessionId,
        sync_id: u64,
    },

    // A malicious peer is found during gossip validation or policy checks.
    MaliciousPeerFound {
        peer: Pubkey,
        violation: GossipViolation,
    },

    // Query some broadcast messages from a peer.
    QueryBroadcastMessages(
        Pubkey,
        Vec<BroadcastMessageQuery>,
        RpcReplyPort<Result<QueryBroadcastMessagesResult, GossipError>>,
    ),
    // The querying of broadcast messages from a peer has timed out.
    QueryBroadcastMessagesTimeout(Pubkey, u64),
    // Try to broadcast BroadcastMessage created by us to the network.
    // We will save and broadcast the messages. Note that we don't check the dependencies of
    // these messages because we assume that the messages created by us are always valid.
    TryBroadcastMessages(Vec<BroadcastMessageWithTimestamp>),
    // Send gossip message to a peer.
    SendGossipMessage(GossipMessageWithTarget),
    // A passive-sync sender only advances its cursor after the frame is sent.
    SendPassiveGossipMessage(GossipMessageWithTarget, RpcReplyPort<PassiveSendOutcome>),
    // Flush reserved outbound gossip payloads whose rate-limit delay has elapsed.
    FlushDelayedOutbound,
    // Update peer filter
    UpdatePeerFilter(Pubkey, Cursor),
    // Received GossipMessage from a peer
    GossipMessageReceived(GossipMessageWithTarget),
}

pub(crate) fn get_gossip_actor_name(pubkey: &Pubkey) -> String {
    format!("gossip actor {pubkey:?}")
}

pub struct GossipConfig {
    pub(crate) pubkey: Option<Pubkey>,
    pub(crate) gossip_network_maintenance_interval: Duration,
    pub(crate) gossip_store_maintenance_interval: Duration,
    pub(crate) gossip_store_prune_interval: Duration,
    pub(crate) announce_private_addr: bool,
    pub(crate) num_targeted_active_syncing_peers: usize,
    pub(crate) num_targeted_outbound_passive_syncing_peers: usize,
    pub(crate) policy: GossipPolicyConfig,
}

impl Default for GossipConfig {
    fn default() -> Self {
        Self {
            pubkey: None,
            gossip_network_maintenance_interval: Duration::from_millis(
                DEFAULT_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS,
            ),
            gossip_store_maintenance_interval: Duration::from_millis(
                DEFAULT_GOSSIP_NETWORK_MAINTENANCE_INTERVAL_MS,
            ),
            gossip_store_prune_interval: PRUNE_STALE_BROADCAST_MESSAGES_INTERVAL,
            announce_private_addr: true,
            num_targeted_active_syncing_peers: MAX_NUM_OF_ACTIVE_SYNCING_PEERS,
            num_targeted_outbound_passive_syncing_peers: MIN_NUM_OF_PASSIVE_SYNCING_PEERS,
            policy: GossipPolicyConfig::default(),
        }
    }
}

impl From<&FiberConfig> for GossipConfig {
    fn from(config: &FiberConfig) -> Self {
        Self {
            pubkey: None,
            gossip_network_maintenance_interval: Duration::from_millis(
                config.gossip_network_maintenance_interval_ms(),
            ),
            gossip_store_maintenance_interval: Duration::from_millis(
                config.gossip_store_maintenance_interval_ms(),
            ),
            gossip_store_prune_interval: PRUNE_STALE_BROADCAST_MESSAGES_INTERVAL,
            announce_private_addr: config.announce_private_addr(),
            num_targeted_active_syncing_peers: config
                .gossip_network_num_targeted_active_syncing_peers
                .unwrap_or(MAX_NUM_OF_ACTIVE_SYNCING_PEERS),
            num_targeted_outbound_passive_syncing_peers: config
                .gossip_network_num_targeted_outbound_passive_syncing_peers
                .unwrap_or(MIN_NUM_OF_PASSIVE_SYNCING_PEERS),
            policy: config.gossip_policy.clone(),
        }
    }
}

pub struct GossipService<S, C> {
    extended_store: ExtendedGossipMessageStore<S>,
    _marker: PhantomData<C>,
}

impl<S, C> GossipService<S, C>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    pub(crate) async fn start(
        gossip_config: GossipConfig,
        store: S,
        chain_actor: ActorRef<CkbChainMessage>,
        chain_client: C,
        network_actor: Option<ActorRef<NetworkActorMessage>>,
        peer_channel_index: PeerChannelIndex,
        supervisor: ActorCell,
    ) -> (Self, GossipProtocolHandle) {
        let GossipConfig {
            pubkey,
            gossip_network_maintenance_interval,
            gossip_store_maintenance_interval,
            gossip_store_prune_interval,
            announce_private_addr,
            num_targeted_active_syncing_peers,
            num_targeted_outbound_passive_syncing_peers,
            policy,
        } = gossip_config;

        let (network_control_sender, network_control_receiver) = oneshot::channel();

        let (store_sender, store_receiver) = oneshot::channel();

        let actor_name = pubkey.as_ref().map(get_gossip_actor_name);
        let (actor, _handle) = ActorRuntime::spawn_linked_instant(
            actor_name,
            GossipActor::new(),
            (
                pubkey,
                network_control_receiver,
                store_sender,
                gossip_network_maintenance_interval,
                gossip_store_maintenance_interval,
                gossip_store_prune_interval,
                announce_private_addr,
                num_targeted_active_syncing_peers,
                num_targeted_outbound_passive_syncing_peers,
                policy,
                store,
                chain_actor,
                chain_client,
                network_actor,
                peer_channel_index,
            ),
            supervisor,
        )
        .expect("start gossip actor");
        let store = store_receiver.await.expect("receive store");
        (
            Self {
                extended_store: store,
                _marker: std::marker::PhantomData,
            },
            GossipProtocolHandle::new(actor, network_control_sender),
        )
    }

    #[cfg(test)]
    pub(crate) fn get_store(&self) -> &S {
        &self.extended_store.store
    }

    pub(crate) fn get_subscriber(&self) -> impl SubscribableGossipMessageStore {
        self.extended_store.clone()
    }
}

pub(crate) struct GossipActor<S, C> {
    _phantom: std::marker::PhantomData<(S, C)>,
}

impl<S, C> GossipActor<S, C>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    fn new() -> Self {
        Self {
            _phantom: Default::default(),
        }
    }

    async fn update_peer_filter(
        &self,
        state: &mut GossipActorState<S>,
        pubkey: &Pubkey,
        after_cursor: &Cursor,
        myself: ActorRef<GossipActorMessage>,
    ) {
        match state.peer_states.get_mut(pubkey) {
            Some(peer_state) => {
                if let Some(filter_processor) = peer_state.filter_processor.as_mut() {
                    filter_processor.update_filter(after_cursor);
                    return;
                }
                let filter_processor = match PeerFilterProcessor::new(
                    state.store.clone(),
                    *pubkey,
                    after_cursor.clone(),
                    myself.clone(),
                    outbound_batch_frame_limit(&state.policy),
                )
                .await
                {
                    Ok(processor) => processor,
                    Err(error) => {
                        debug!(
                            "Failed to start peer filter processor actor {:?}, error: {:?}. maybe the previous actor haven't terminated, retry later",
                            pubkey, error
                        );
                        let retry_peer = *pubkey;
                        let retry_cursor = after_cursor.clone();
                        myself.send_after(UPDATE_PEER_FILTER_RETRY_DELAY, move || {
                            GossipActorMessage::UpdatePeerFilter(retry_peer, retry_cursor)
                        });
                        return;
                    }
                };
                peer_state.filter_processor = Some(filter_processor);
                // Also start passive syncer to peer so that we have less silos.
                if peer_state.sync_status.can_start_passive_syncing() {
                    state.start_passive_syncer(pubkey).await;
                }
            }
            None => {
                warn!(
                    "Received BroadcastMessagesFilter from unknown peer: {:?}",
                    pubkey
                );
            }
        };
    }
}

#[derive(Clone, Debug)]
struct DelayedGossipMessage {
    target: Pubkey,
    message: GossipMessage,
    reserved_bytes: u64,
    ready_at_ms: u64,
}

#[derive(Debug, Default)]
struct DelayedGossipMessageQueue {
    per_peer_capacity: usize,
    per_peer_bytes: HashMap<Pubkey, u64>,
    total_bytes: u64,
    messages: VecDeque<DelayedGossipMessage>,
}

impl DelayedGossipMessageQueue {
    fn new(capacity: usize) -> Self {
        Self {
            per_peer_capacity: capacity,
            per_peer_bytes: HashMap::new(),
            total_bytes: 0,
            messages: VecDeque::new(),
        }
    }

    fn push(&mut self, message: DelayedGossipMessage) -> bool {
        if self.is_full_for_peer(&message.target) {
            return false;
        }
        self.add_message_accounting(&message);
        self.messages.push_back(message);
        true
    }

    fn add_message_accounting(&mut self, message: &DelayedGossipMessage) {
        let peer_bytes = self.per_peer_bytes.entry(message.target).or_default();
        *peer_bytes = peer_bytes.saturating_add(message.reserved_bytes);
        self.total_bytes = self.total_bytes.saturating_add(message.reserved_bytes);
    }

    fn is_full_for_peer(&self, peer: &Pubkey) -> bool {
        self.messages
            .iter()
            .filter(|message| &message.target == peer)
            .count()
            >= self.per_peer_capacity
    }

    fn queued_bytes_for_peer(&self, peer: &Pubkey) -> u64 {
        self.per_peer_bytes.get(peer).copied().unwrap_or_default()
    }

    fn exceeds_peer_byte_capacity(&self, peer: &Pubkey, bytes: u64, capacity: Option<u64>) -> bool {
        capacity.is_some_and(|capacity| {
            self.queued_bytes_for_peer(peer).saturating_add(bytes) > capacity
        })
    }

    fn exceeds_global_byte_capacity(&self, bytes: u64, capacity: Option<u64>) -> bool {
        capacity.is_some_and(|capacity| self.total_bytes.saturating_add(bytes) > capacity)
    }

    fn next_ready_at_ms(&self) -> Option<u64> {
        self.messages
            .iter()
            .map(|message| message.ready_at_ms)
            .min()
    }

    fn drain_ready(&mut self, now_ms: u64) -> Vec<DelayedGossipMessage> {
        let mut ready = Vec::new();
        let mut pending = VecDeque::with_capacity(self.messages.len());
        while let Some(message) = self.messages.pop_front() {
            if message.ready_at_ms <= now_ms {
                self.remove_message_accounting(&message);
                ready.push(message);
            } else {
                pending.push_back(message);
            }
        }
        self.messages = pending;
        ready
    }

    fn remove_peer(&mut self, peer: &Pubkey) -> Vec<DelayedGossipMessage> {
        let mut removed = Vec::new();
        let mut retained = VecDeque::with_capacity(self.messages.len());
        while let Some(message) = self.messages.pop_front() {
            if &message.target == peer {
                self.remove_message_accounting(&message);
                removed.push(message);
            } else {
                retained.push_back(message);
            }
        }
        self.messages = retained;
        removed
    }

    fn remove_message_accounting(&mut self, message: &DelayedGossipMessage) {
        let peer = &message.target;
        if let Some(bytes) = self.per_peer_bytes.get_mut(peer) {
            *bytes = bytes.saturating_sub(message.reserved_bytes);
            if *bytes == 0 {
                self.per_peer_bytes.remove(peer);
            }
        }
        self.total_bytes = self.total_bytes.saturating_sub(message.reserved_bytes);
    }
}

pub struct GossipSyncingActorState<S> {
    peer_pubkey: Pubkey,
    session_id: SessionId,
    sync_id: u64,
    gossip_actor: ActorRef<GossipActorMessage>,
    store: ExtendedGossipMessageStore<S>,
    // The problem of using the cursor from the store is that a malicious peer may only
    // send large cursor to us, which may cause us to miss some messages.
    // So we decide to keep a cursor for each peer.
    // Of course, using different cursor for different peers will waste
    // some bandwidth by requesting the same messages from different peers.
    cursor: Cursor,
    request_id: u64,
    inflight_requests: HashMap<u64, InflightGetBroadcastMessagesRequest>,
    consecutive_no_progress: usize,
}

struct InflightGetBroadcastMessagesRequest {
    requested_count: u16,
    timeout_handle: JoinHandle<Result<(), MessagingErr<GossipSyncingActorMessage>>>,
}

struct PendingQueryBroadcastMessages {
    requested_count: usize,
    reply: RpcReplyPort<Result<QueryBroadcastMessagesResult, GossipError>>,
}

impl<S> GossipSyncingActorState<S> {
    fn new(
        peer_pubkey: Pubkey,
        session_id: SessionId,
        sync_id: u64,
        gossip_actor: ActorRef<GossipActorMessage>,
        store: ExtendedGossipMessageStore<S>,
        cursor: Cursor,
    ) -> Self {
        Self {
            peer_pubkey,
            session_id,
            sync_id,
            gossip_actor,
            store,
            cursor,
            inflight_requests: Default::default(),
            request_id: 0,
            consecutive_no_progress: 0,
        }
    }

    fn get_cursor(&self) -> &Cursor {
        &self.cursor
    }

    fn get_and_increment_request_id(&mut self) -> u64 {
        let id = self.request_id;
        self.request_id += 1;
        id
    }

    fn update_cursor_if_advanced(&mut self, cursor: Cursor) -> bool {
        if cursor <= self.cursor {
            return false;
        }
        self.cursor = cursor;
        self.consecutive_no_progress = 0;
        true
    }

    fn record_no_progress(
        &mut self,
        myself: &ActorRef<GossipSyncingActorMessage>,
        reason: &'static str,
    ) -> bool {
        self.consecutive_no_progress = self.consecutive_no_progress.saturating_add(1);
        if self.consecutive_no_progress < MAX_CONSECUTIVE_ACTIVE_SYNC_NO_PROGRESS {
            return false;
        }

        warn!(
            "Aborting active sync with peer {:?} after {} consecutive no-progress events: {}",
            &self.peer_pubkey, self.consecutive_no_progress, reason
        );
        self.gossip_actor
            .send_message(GossipActorMessage::ActiveSyncingAborted {
                peer: self.peer_pubkey,
                session_id: self.session_id,
                sync_id: self.sync_id,
            })
            .expect("gossip actor alive");
        myself.stop(Some(format!("Active sync made no progress: {reason}")));
        true
    }
}

pub(crate) struct GossipSyncingActor<S> {
    _phantom: std::marker::PhantomData<S>,
}

impl<S> GossipSyncingActor<S> {
    fn new() -> Self {
        Self {
            _phantom: Default::default(),
        }
    }
}

#[derive(AsRefStr)]
pub(crate) enum GossipSyncingActorMessage {
    // A GetBroadcastMessages request to the syncing peer has timed out.
    RequestTimeout(u64),
    // A GetBroadcastMessagesResult response from the syncing peer.
    ResponseReceived(GetBroadcastMessagesResult),
    // Initiate a new GetBroadcastMessages request.
    // Mostly triggered by a timeout or a response received.
    NewGetRequest(),
}

#[async_trait::async_trait]
impl<S> Actor for GossipSyncingActor<S>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
{
    type Msg = GossipSyncingActorMessage;
    type State = GossipSyncingActorState<S>;
    type Arguments = (
        Pubkey,
        SessionId,
        u64,
        ActorRef<GossipActorMessage>,
        ExtendedGossipMessageStore<S>,
        Cursor,
    );

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        (peer_pubkey, session_id, sync_id, gossip_actor, store, cursor): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        myself
            .send_message(GossipSyncingActorMessage::NewGetRequest())
            .expect("gossip syncing actor alive");
        Ok(GossipSyncingActorState::new(
            peer_pubkey,
            session_id,
            sync_id,
            gossip_actor,
            store,
            cursor,
        ))
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "GossipStoreActor",
            message.as_ref().to_string(),
            "fiber.gossip_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            GossipSyncingActorMessage::RequestTimeout(request_id) => {
                if state.inflight_requests.remove(&request_id).is_none() {
                    return Ok(());
                }
                observe_active_sync_timeout();
                if state.record_no_progress(&myself, "request timed out") {
                    return Ok(());
                }
                myself
                    .send_message(GossipSyncingActorMessage::NewGetRequest())
                    .expect("gossip syncing actor alive");
            }
            GossipSyncingActorMessage::ResponseReceived(result) => {
                trace!(
                    "Received GetBroadcastMessages response from peer {:?}: {:?}",
                    &state.peer_pubkey,
                    result
                );
                if let Some(inflight) = state.inflight_requests.remove(&result.id) {
                    // Stop the timeout notification.
                    inflight.timeout_handle.abort();
                    if result.messages.len() > inflight.requested_count as usize {
                        warn!(
                            "Received oversized GetBroadcastMessagesResult from peer {:?}: messages = {}, requested = {}",
                            state.peer_pubkey,
                            result.messages.len(),
                            inflight.requested_count
                        );
                        myself.stop(Some(
                            "Received oversized GetBroadcastMessagesResult".to_string(),
                        ));
                        state
                            .gossip_actor
                            .send_message(GossipActorMessage::MaliciousPeerFound {
                                peer: state.peer_pubkey,
                                violation: GossipViolation::InvalidSyncResponse,
                            })
                            .expect("gossip actor alive");
                        return Ok(());
                    }
                    let messages = result.messages;
                    // If we are receiving an empty response, then the syncing process is finished.
                    if messages.is_empty() {
                        state
                            .gossip_actor
                            .send_message(GossipActorMessage::ActiveSyncingFinished {
                                peer: state.peer_pubkey,
                                session_id: state.session_id,
                                sync_id: state.sync_id,
                                cursor: state.cursor.clone(),
                            })
                            .expect("gossip actor alive");
                        myself.stop(Some("Active syncing finished".to_string()));
                        return Ok(());
                    }

                    let no_progress_reason = match call!(
                        &state.store.actor,
                        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
                        state.peer_pubkey,
                        messages
                    ) {
                        Ok(ActiveSyncSaveMessagesResult::Validated(cursor)) => {
                            if state.update_cursor_if_advanced(cursor) {
                                None
                            } else {
                                Some("validated cursor did not advance")
                            }
                        }
                        Ok(ActiveSyncSaveMessagesResult::Pending) => Some("messages are pending"),
                        Ok(ActiveSyncSaveMessagesResult::Rejected(violation)) => {
                            warn!(
                                "Active sync response from peer {:?} rejected: {:?}",
                                &state.peer_pubkey, violation
                            );
                            state
                                .gossip_actor
                                .send_message(GossipActorMessage::ActiveSyncingAborted {
                                    peer: state.peer_pubkey,
                                    session_id: state.session_id,
                                    sync_id: state.sync_id,
                                })
                                .expect("gossip actor alive");
                            myself.stop(Some("Rejected active sync response".to_string()));
                            return Ok(());
                        }
                        Err(error) => {
                            warn!(
                                "Failed to save active sync messages from peer {:?}: {:?}",
                                &state.peer_pubkey, error
                            );
                            state
                                .gossip_actor
                                .send_message(GossipActorMessage::MaliciousPeerFound {
                                    peer: state.peer_pubkey,
                                    violation: GossipViolation::InvalidSyncResponse,
                                })
                                .expect("gossip actor alive");
                            state
                                .gossip_actor
                                .send_message(GossipActorMessage::ActiveSyncingAborted {
                                    peer: state.peer_pubkey,
                                    session_id: state.session_id,
                                    sync_id: state.sync_id,
                                })
                                .expect("gossip actor alive");
                            myself.stop(Some("Failed to save active sync messages".to_string()));
                            return Ok(());
                        }
                    };
                    if let Some(reason) = no_progress_reason {
                        if state.record_no_progress(&myself, reason) {
                            return Ok(());
                        }
                        trace!(
                            "Deferring active sync cursor advancement for peer {:?}: {}",
                            &state.peer_pubkey,
                            reason
                        );
                        std::mem::drop(myself.send_after(DEFERRED_SYNC_CURSOR_RETRY_DELAY, || {
                            GossipSyncingActorMessage::NewGetRequest()
                        }));
                        return Ok(());
                    }
                    trace!(
                        "Sending new GetBroadcastMessages request after receiving response: pubkey {:?}",
                        &state.peer_pubkey
                    );
                    myself
                        .send_message(GossipSyncingActorMessage::NewGetRequest())
                        .expect("gossip syncing actor alive");
                } else {
                    warn!(
                        "Received GetBroadcastMessages response from peer {:?} with unknown request id: {:?}",
                        state.peer_pubkey, result
                    );
                }
            }
            GossipSyncingActorMessage::NewGetRequest() => {
                let latest_cursor = state.get_cursor().clone();
                let request_id = state.get_and_increment_request_id();
                trace!(
                    "Sending GetBroadcastMessages request to peers: request_id {}, latest_cursor {:?}",
                    request_id, latest_cursor
                );
                let request = GossipMessage::GetBroadcastMessages(GetBroadcastMessages {
                    id: request_id,
                    chain_hash: get_chain_hash(),
                    after_cursor: latest_cursor,
                    count: DEFAULT_NUM_OF_BROADCAST_MESSAGE,
                });
                // Send a new GetBroadcastMessages request to the newly-connected peer.
                // If we have less than NUM_SIMULTANEOUS_GET_REQUESTS requests inflight.
                if state.inflight_requests.len() > NUM_SIMULTANEOUS_GET_REQUESTS {
                    return Ok(());
                }
                state
                    .gossip_actor
                    .send_message(GossipActorMessage::SendGossipMessage(
                        GossipMessageWithTarget {
                            target: state.peer_pubkey,
                            message: request,
                        },
                    ))
                    .expect("gossip actor alive");
                // Send a timeout message to myself after 20 seconds, which will then send another GetRequest.
                let handle = myself.send_after(GET_REQUEST_TIMEOUT, move || {
                    GossipSyncingActorMessage::RequestTimeout(request_id)
                });
                // If the request with the same request_id is completed before the timeout,
                // we will use this handle to cancel the timeout notification.
                state.inflight_requests.insert(
                    request_id,
                    InflightGetBroadcastMessagesRequest {
                        requested_count: DEFAULT_NUM_OF_BROADCAST_MESSAGE,
                        timeout_handle: handle,
                    },
                );
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct PeerFilterProcessor {
    // It is sometimes useful to get the filter from the processor (e.g.
    // when we need to actively send a message to the peer).
    filter: Cursor,
    // The actor which watches the store updates and sends corresponding messages to the peer.
    actor: ActorRef<PeerFilterProcessorMessage>,
    stopped: bool,
}

impl PeerFilterProcessor {
    async fn new<S>(
        store: ExtendedGossipMessageStore<S>,
        peer: Pubkey,
        filter: Cursor,
        gossip_actor: ActorRef<GossipActorMessage>,
        frame_limit: usize,
    ) -> Result<Self, ActorProcessingErr>
    where
        S: GossipMessageStore + Clone + Send + Sync + 'static,
    {
        let supervisor = gossip_actor.get_cell();
        let (actor, _) = Actor::spawn_linked(
            Some(format!(
                "peer filter actor for peer {:?} supervised by {:?}",
                &peer,
                gossip_actor.get_id(),
            )),
            PeerFilterActor {
                store,
                peer,
                gossip_actor,
                frame_limit,
            },
            filter.clone(),
            supervisor,
        )
        .await?;
        Ok(Self {
            filter,
            actor,
            stopped: false,
        })
    }

    fn update_filter(&mut self, filter: &Cursor) {
        self.filter = filter.clone();
        self.actor
            .send_message(PeerFilterProcessorMessage::UpdateFilter(filter.clone()))
            .expect("peer filter processor actor alive");
    }

    fn stop(&mut self, reason: String) {
        if !self.stopped {
            self.stopped = true;
            self.actor.stop(Some(reason));
        }
    }
}

impl Drop for PeerFilterProcessor {
    fn drop(&mut self) {
        self.stop("peer filter processor dropped".to_string());
    }
}

struct PeerFilterActor<S> {
    store: ExtendedGossipMessageStore<S>,
    peer: Pubkey,
    gossip_actor: ActorRef<GossipActorMessage>,
    frame_limit: usize,
}

pub(crate) enum PassiveSendOutcome {
    Accepted,
    Retry,
    RetryAfter(Duration),
    Disconnected,
}

enum PeerFilterProcessorMessage {
    StoreChanged,
    Pump,
    Retry,
    UpdateFilter(Cursor),
}

#[derive(Default)]
struct PeerFilterNotification {
    queued: bool,
    earliest_cursor: Option<Cursor>,
}

struct PeerFilterActorState {
    subscription: u64,
    filter: Cursor,
    cursor: Cursor,
    buffered: Vec<BroadcastMessageWithTimestamp>,
    pending: Option<(GossipMessage, Cursor)>,
    retry_scheduled: bool,
    notification: Arc<StdMutex<PeerFilterNotification>>,
}

impl PeerFilterActorState {
    fn needs_rewind(&self, earliest: &Cursor) -> bool {
        earliest <= &self.cursor
            || self
                .pending
                .as_ref()
                .is_some_and(|(_, cursor)| earliest <= cursor)
            || self
                .buffered
                .last()
                .is_some_and(|last| earliest <= &last.cursor())
    }
}

fn first_passive_frame(
    messages: &[BroadcastMessageWithTimestamp],
    frame_limit: usize,
) -> (Option<GossipMessage>, Option<Cursor>) {
    let empty_size = GossipMessage::BroadcastMessagesFilterResult(
        BroadcastMessagesFilterResult::new(Vec::new()),
    )
    .to_molecule_bytes()
    .len();
    let mut frame_size = empty_size;
    let mut frame_messages = Vec::new();
    let mut cursor = None;
    for stored in messages {
        let message: BroadcastMessage = stored.clone().into();
        let Some(message_size) = broadcast_message_frame_size(&message) else {
            cursor = Some(stored.cursor());
            continue;
        };
        if empty_size + message_size > MAX_SERVICE_PROTOCOAL_DATA_SIZE {
            cursor = Some(stored.cursor());
            continue;
        }
        if !frame_messages.is_empty()
            && (frame_messages.len() == MAX_NUM_OF_BROADCAST_MESSAGES as usize
                || frame_size + message_size > frame_limit)
        {
            break;
        }
        frame_messages.push(message);
        cursor = Some(stored.cursor());
        frame_size += message_size;
    }
    let frame = (!frame_messages.is_empty()).then(|| {
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(
            frame_messages,
        ))
    });
    (frame, cursor)
}

#[async_trait::async_trait]
impl<S> Actor for PeerFilterActor<S>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
{
    type Msg = PeerFilterProcessorMessage;
    type State = PeerFilterActorState;
    type Arguments = Cursor;

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        filter_cursor: Cursor,
    ) -> Result<Self::State, ActorProcessingErr> {
        let (subscription, ready, output_port) = call!(
            &self.store.actor,
            ExtendedGossipMessageStoreMessage::NewSubscription,
            filter_cursor.clone(),
            false
        )?;
        let notification = Arc::new(StdMutex::new(PeerFilterNotification::default()));
        let notification_for_updates = notification.clone();
        output_port.subscribe(myself.clone(), move |updates| {
            let mut state = notification_for_updates.lock().expect("notification lock");
            for message in updates.messages {
                let cursor = message.cursor();
                if state
                    .earliest_cursor
                    .as_ref()
                    .is_none_or(|old| cursor < *old)
                {
                    state.earliest_cursor = Some(cursor);
                }
            }
            if state.queued {
                None
            } else {
                state.queued = true;
                Some(PeerFilterProcessorMessage::StoreChanged)
            }
        });
        ready.send(()).expect("notify store subscription ready");
        myself.send_message(PeerFilterProcessorMessage::Pump)?;
        Ok(PeerFilterActorState {
            subscription,
            filter: filter_cursor.clone(),
            cursor: filter_cursor,
            buffered: Vec::new(),
            pending: None,
            retry_scheduled: false,
            notification,
        })
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            PeerFilterProcessorMessage::StoreChanged
            | PeerFilterProcessorMessage::Pump
            | PeerFilterProcessorMessage::Retry => {
                if matches!(message, PeerFilterProcessorMessage::Retry) {
                    state.retry_scheduled = false;
                }
                let earliest = {
                    let mut notification = state.notification.lock().expect("notification lock");
                    notification.queued = false;
                    notification.earliest_cursor.take()
                };
                if earliest
                    .as_ref()
                    .is_some_and(|earliest| state.needs_rewind(earliest))
                {
                    let earliest = earliest.expect("rewind requires a notification cursor");
                    // Start just before the late write, so the peer sees it without
                    // replaying the entire history already accepted by the sender.
                    let previous = self
                        .store
                        .store
                        .get_broadcast_messages_reverse(Some(&earliest), 1)
                        .into_iter()
                        .next()
                        .map(|previous| previous.cursor())
                        .filter(|previous| *previous > state.filter)
                        .unwrap_or_else(|| state.filter.clone());
                    // A predecessor inside the pending frame has not been sent yet.
                    // Never advance beyond the last accepted cursor while rewinding.
                    state.cursor = state.cursor.clone().min(previous);
                    state.buffered.clear();
                    state.pending = None;
                }
                if state.retry_scheduled {
                    return Ok(());
                }
                if state.pending.is_none() {
                    if state.buffered.is_empty() {
                        state.buffered = self.store.store.get_broadcast_messages(
                            &state.cursor,
                            DEFAULT_NUM_OF_BROADCAST_MESSAGE as usize,
                        );
                    }
                    let (frame, cursor) = first_passive_frame(&state.buffered, self.frame_limit);
                    let Some(cursor) = cursor else {
                        return Ok(());
                    };
                    if let Some(frame) = frame {
                        state.pending = Some((frame, cursor));
                    } else {
                        state.cursor = cursor.clone();
                        state.buffered.retain(|message| message.cursor() > cursor);
                        myself.send_message(PeerFilterProcessorMessage::Pump)?;
                        return Ok(());
                    }
                }
                let (frame, cursor) = state.pending.as_ref().expect("pending frame");
                match call!(
                    self.gossip_actor,
                    GossipActorMessage::SendPassiveGossipMessage,
                    GossipMessageWithTarget {
                        target: self.peer,
                        message: frame.clone(),
                    }
                )? {
                    PassiveSendOutcome::Accepted => {
                        state.cursor = cursor.clone();
                        state.buffered.retain(|message| message.cursor() > *cursor);
                        state.pending = None;
                        myself.send_message(PeerFilterProcessorMessage::Pump)?;
                    }
                    PassiveSendOutcome::Retry => {
                        state.retry_scheduled = true;
                        myself.send_after(Duration::from_millis(100), || {
                            PeerFilterProcessorMessage::Retry
                        });
                    }
                    PassiveSendOutcome::RetryAfter(delay) => {
                        state.retry_scheduled = true;
                        myself.send_after(
                            delay.clamp(Duration::from_millis(100), Duration::from_secs(1)),
                            || PeerFilterProcessorMessage::Retry,
                        );
                    }
                    PassiveSendOutcome::Disconnected => {
                        myself.stop(Some("passive gossip peer disconnected".to_string()));
                    }
                }
            }
            PeerFilterProcessorMessage::UpdateFilter(cursor) => {
                state.filter = cursor.clone();
                state.cursor = cursor.clone();
                state.buffered.clear();
                state.pending = None;
                self.store
                    .update_subscription(&state.subscription, cursor)
                    .await
                    .expect("update subscription");
                myself.send_message(PeerFilterProcessorMessage::Pump)?;
            }
        }
        Ok(())
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _ = self.store.unsubscribe(&state.subscription).await;
        Ok(())
    }
}

// The PeerSyncStatus is used to track the syncing status with a peer.
// Typically, on startup, we will actively obtain the latest messages from the peer.
// After the peer returns a empty response for broadcast messages, we deem that we
// are now in sync with the peer. We will then find if we have been in sync with
// enough number of peers. If not, continue above process.
// After we have been in sync with enough number of peers, we will send a
// BroadcastMessageFilter to enough number of peers to passively receive
// updates.
#[derive(Debug)]
struct ActiveSyncSession {
    session_id: SessionId,
    sync_id: u64,
    actor: ActorRef<GossipSyncingActorMessage>,
    started_at_ms: u64,
}

#[derive(Debug)]
#[allow(dead_code)]
struct FinishedActiveSyncSession {
    session_id: SessionId,
    sync_id: u64,
    finished_at_ms: u64,
    cursor: Cursor,
}

#[derive(Debug)]
#[allow(dead_code)]
enum PeerSyncStatus {
    // We are not syncing with the peer.
    NotSyncing(),
    // We are actively sending GetBroadcastMessages to the peer.
    // The actor here is responsible to get syncing process running.
    ActiveGet(ActiveSyncSession),
    // We are only passively receiving messages from the peer.
    // The cursor here is the filter that we sent to the peer.
    PassiveFilter(Cursor),
    // We have finished syncing with the peer. The cursor here is the latest cursor
    // that we have received from the peer. The u64 here is the timestamp
    // of the finishing syncing time.
    FinishedActiveSyncing(FinishedActiveSyncSession),
    // We attempted active syncing with the peer, but the sync actor failed before completion.
    FailedActiveSyncing(u64),
}

impl PeerSyncStatus {
    fn is_passive_syncing(&self) -> bool {
        matches!(self, PeerSyncStatus::PassiveFilter(_))
    }

    fn is_active_syncing(&self) -> bool {
        matches!(self, PeerSyncStatus::ActiveGet(_))
    }

    fn is_finished_active_syncing(&self) -> bool {
        matches!(self, PeerSyncStatus::FinishedActiveSyncing(_))
    }

    fn can_start_active_syncing(&self, now_ms: u64) -> bool {
        match self {
            PeerSyncStatus::NotSyncing() => true,
            PeerSyncStatus::FailedActiveSyncing(retry_after_ms) => now_ms >= *retry_after_ms,
            PeerSyncStatus::ActiveGet(_)
            | PeerSyncStatus::PassiveFilter(_)
            | PeerSyncStatus::FinishedActiveSyncing(_) => false,
        }
    }

    fn can_start_passive_syncing(&self) -> bool {
        !self.is_passive_syncing() && !self.is_active_syncing()
    }
}

impl Default for PeerSyncStatus {
    fn default() -> Self {
        Self::NotSyncing()
    }
}

#[derive(Debug)]
struct PeerState {
    session_id: SessionId,
    session_type: SessionType,
    // The filter is a cursor that the peer sent to us. We will only send messages to the peer
    // that are newer than the cursor. If the peer has not sent us a filter, we will not actively
    // send messages to the peer. If the peer sends us a new filter, we will update this field,
    // and send all the messages after the cursor to the peer immediately.
    filter_processor: Option<PeerFilterProcessor>,
    // The status of the peer syncing.
    sync_status: PeerSyncStatus,
}

impl Drop for PeerState {
    fn drop(&mut self) {
        if let Some(mut filter_processor) = self.filter_processor.take() {
            filter_processor.stop("peer state dropped".to_string());
        }
        if let PeerSyncStatus::ActiveGet(session) = &self.sync_status {
            session.actor.stop(Some("peer state dropped".to_string()));
        }
    }
}

impl PeerState {
    fn new(session_id: SessionId, session_type: SessionType) -> Self {
        Self {
            session_id,
            session_type,
            filter_processor: Default::default(),
            sync_status: Default::default(),
        }
    }

    fn change_sync_status(&mut self, new_status: PeerSyncStatus) {
        self.sync_status = new_status;
    }
}

// This ExtendedGossipMessageStore is used to store the gossip messages and their dependencies.
// It enhances the GossipMessageStore trait with the ability to check the dependencies of the messages,
// and occasionally send out messages that are saved out of order (a message with smaller timestamp
// was saved before a message with larger timestamp).
#[derive(Clone)]
pub struct ExtendedGossipMessageStore<S> {
    // It is possible to re-implement all the store functions by message-passing to the actor.
    // But it is tedious to do so. So we just store the store here.
    // We need to get/save broadcast messages from/to the store. We can use this field directly.
    // Be careful while saving messages to the store. We should send SaveMessage message to the actor
    // because we must ask the actor do some bookkeeping work (e.g. check if the dependencies of
    // the message are already saved).
    pub(crate) store: S,
    // The actor that is responsible for book-keep the messages to be saved to the store,
    // and send messages to the subscribers.
    pub(crate) actor: ActorRef<ExtendedGossipMessageStoreMessage>,
}

impl<S> ExtendedGossipMessageStore<S> {
    fn get_store(&self) -> &S {
        &self.store
    }
}

impl<S> ExtendedGossipMessageStore<S>
where
    S: GossipMessageStore + Send + Sync + Clone + 'static,
{
    #[allow(clippy::too_many_arguments)]
    async fn new<C: CkbChainClient + Clone + Send + Sync + 'static>(
        maintenance_interval: Duration,
        announce_private_addr: bool,
        inbound_channel_update: ChannelUpdateRateLimitConfig,
        store: S,
        gossip_actor: ActorRef<GossipActorMessage>,
        latest_remote_broadcast_timestamp: Arc<AtomicU64>,
        chain_actor: ActorRef<CkbChainMessage>,
        chain_client: C,
        supervisor: ActorCell,
    ) -> Self {
        let (actor, _) = Actor::spawn_linked(
            Some(format!(
                "gossip message store actor supervised by {:?}",
                supervisor.get_id()
            )),
            ExtendedGossipMessageStoreActor::new(),
            (
                maintenance_interval,
                announce_private_addr,
                inbound_channel_update,
                store.clone(),
                gossip_actor,
                latest_remote_broadcast_timestamp.clone(),
                chain_actor,
                chain_client.clone(),
            ),
            supervisor,
        )
        .await
        .expect("start gossip message actor store");

        Self { store, actor }
    }
}

#[async_trait::async_trait]
impl<S: GossipMessageStore + Sync> SubscribableGossipMessageStore
    for ExtendedGossipMessageStore<S>
{
    type Subscription = u64;
    type Error = Error;

    async fn subscribe<
        TReceiverMsg: ractor::Message,
        F: Fn(GossipMessageUpdates) -> Option<TReceiverMsg> + Send + 'static,
    >(
        &self,
        cursor: Cursor,
        receiver: ActorRef<TReceiverMsg>,
        converter: F,
    ) -> Result<Self::Subscription, Self::Error> {
        match call!(
            &self.actor,
            ExtendedGossipMessageStoreMessage::NewSubscription,
            cursor,
            true
        ) {
            Ok((subscription, tx, output_port)) => {
                output_port.subscribe(receiver, converter);
                // It is sometimes possible that some messages are sent to the output_port even
                // before we subscribe to it (in this case we will miss these messages).
                // So we use a channel to notify that we have already subscribed to the output_port,
                // and messages can now be sent to the output_port.
                tx.send(()).expect("notify new subscription ready");
                Ok(subscription)
            }
            Err(e) => Err(Error::InternalError(anyhow::anyhow!(e.to_string()))),
        }
    }

    async fn update_subscription(
        &self,
        subscription: &Self::Subscription,
        cursor: Cursor,
    ) -> Result<(), Self::Error> {
        const DEFAULT_TIMEOUT: u64 = Duration::from_secs(5).as_millis() as u64;
        call_t!(
            &self.actor,
            ExtendedGossipMessageStoreMessage::UpdateSubscription,
            DEFAULT_TIMEOUT,
            *subscription,
            Some(cursor)
        )
        .map_err(|e| Error::InternalError(anyhow::anyhow!(e.to_string())))
    }

    async fn unsubscribe(&self, subscription: &Self::Subscription) -> Result<(), Self::Error> {
        const DEFAULT_TIMEOUT: u64 = Duration::from_secs(5).as_millis() as u64;
        call_t!(
            &self.actor,
            ExtendedGossipMessageStoreMessage::UpdateSubscription,
            DEFAULT_TIMEOUT,
            *subscription,
            None
        )
        .map_err(|e| Error::InternalError(anyhow::anyhow!(e.to_string())))
    }
}

struct BroadcastMessageOutput {
    // The filter that a subscriber has set.
    filter: Cursor,
    // A port that from which the subscriber will receive messages and from which we will send messages to the subscriber.
    output_port: Arc<OutputPort<GossipMessageUpdates>>,
}

impl BroadcastMessageOutput {
    fn new(filter: Cursor, output_port: Arc<OutputPort<GossipMessageUpdates>>) -> Self {
        Self {
            filter,
            output_port,
        }
    }
}

#[derive(thiserror::Error, Debug)]

pub enum GossipError {
    #[error("Request timeout")]
    Timeout,
    #[error("Invalid request: {0}")]
    InvalidRequest(String),
    #[error("Invalid response: {0}")]
    InvalidResponse(String),
    #[error("Failed to send message: {0:?}")]
    FailedToSendMessage(Error),
}

// This is the error type for processing the gossip messages.
// Sometimes we can't be very sure of if a gossip message is valid on a first sight.
// For example, a ChannelUpdate message may be signed with a different node's key,
// but we won't be able to find this out until we have the corresponding ChannelAnnouncement.
#[derive(Debug, Clone, thiserror::Error)]
pub enum GossipMessageProcessingError {
    #[error("The message timestamp is too far in the future: expected to before {1}, has {0}")]
    MessageTooNew(u64, u64),
    #[error("Failed to process the message: {0}")]
    ProcessingError(String),
    /// The Molecule-encoded broadcast message exceeds the local size limit; the value is bytes.
    #[error("Node announcement exceeds the local size limit: {0} bytes")]
    OversizedNodeAnnouncement(usize),
    #[error("Channel announcement cannot fit a dependency query reply: {0} bytes")]
    OversizedChannelAnnouncement(usize),
    #[error("Incomplete gossip message backlog is full")]
    IncompleteBacklogFull,
    #[error("Global gossip message backlog is full")]
    GlobalBacklogFull,
    #[error("A newer message is already saved: {0:?}")]
    NewerMessageSaved(BroadcastMessageWithTimestamp),
}

impl GossipMessageProcessingError {
    fn violation(&self) -> Option<GossipViolation> {
        match self {
            GossipMessageProcessingError::MessageTooNew(_, _)
            | GossipMessageProcessingError::ProcessingError(_) => {
                Some(GossipViolation::PolicyRejectedMessage)
            }
            GossipMessageProcessingError::OversizedNodeAnnouncement(_)
            | GossipMessageProcessingError::OversizedChannelAnnouncement(_)
            | GossipMessageProcessingError::IncompleteBacklogFull
            | GossipMessageProcessingError::GlobalBacklogFull
            | GossipMessageProcessingError::NewerMessageSaved(_) => None,
        }
    }

    fn rejected_broadcast_metrics_reason(&self) -> &'static str {
        match self {
            GossipMessageProcessingError::MessageTooNew(_, _) => "message_too_new",
            GossipMessageProcessingError::ProcessingError(_) => "processing_error",
            GossipMessageProcessingError::OversizedNodeAnnouncement(_) => {
                "oversized_node_announcement"
            }
            GossipMessageProcessingError::OversizedChannelAnnouncement(_) => {
                "oversized_channel_announcement"
            }
            GossipMessageProcessingError::IncompleteBacklogFull => "incomplete_backlog_full",
            GossipMessageProcessingError::GlobalBacklogFull => "global_backlog_full",
            GossipMessageProcessingError::NewerMessageSaved(_) => "newer_message_saved",
        }
    }
}

#[derive(Debug, thiserror::Error)]
enum VerifyBroadcastMessageError {
    #[error("InvalidParameter: {0}")]
    InvalidParameter(String),
    #[error("Deferred channel announcement verification for {0:?}: {1}")]
    DeferredChannelAnnouncementVerification(OutPoint, String),
    #[error("Stale channel announcement (block timestamp {0}): {1}")]
    StaleChannelAnnouncement(u64, String),
}

impl VerifyBroadcastMessageError {
    fn rejected_broadcast_metrics_reason(&self) -> &'static str {
        match self {
            VerifyBroadcastMessageError::InvalidParameter(_) => "verify_invalid",
            VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(_, _) => {
                "verify_deferred_channel_announcement"
            }
            VerifyBroadcastMessageError::StaleChannelAnnouncement(_, _) => {
                "verify_stale_channel_announcement"
            }
        }
    }
}

impl From<VerifyBroadcastMessageError> for Error {
    fn from(error: VerifyBroadcastMessageError) -> Self {
        match error {
            VerifyBroadcastMessageError::InvalidParameter(message) => {
                Error::InvalidParameter(message)
            }
            VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                outpoint,
                message,
            ) => Error::DeferredChannelAnnouncementVerification(outpoint, message),
            VerifyBroadcastMessageError::StaleChannelAnnouncement(_, message) => {
                Error::InvalidParameter(message)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum InsertMessageStatus {
    Inserted,
    InsertedDuplicate,
    Duplicate,
}

#[derive(Debug)]
pub(crate) enum ActiveSyncSaveMessagesResult {
    Validated(Cursor),
    Pending,
    Rejected(GossipViolation),
}

const MAX_VERIFIED_SPENT_CHANNEL_OUTPOINTS: usize = 4096;

#[derive(Default)]
struct VerifiedSpentOutpoints {
    set: HashSet<OutPoint>,
    order: VecDeque<OutPoint>,
}

impl VerifiedSpentOutpoints {
    fn contains(&self, outpoint: &OutPoint) -> bool {
        self.set.contains(outpoint)
    }

    fn insert(&mut self, outpoint: OutPoint) {
        if self.set.insert(outpoint.clone()) {
            self.order.push_back(outpoint);
            while self.order.len() > MAX_VERIFIED_SPENT_CHANNEL_OUTPOINTS {
                if let Some(evicted) = self.order.pop_front() {
                    self.set.remove(&evicted);
                }
            }
        }
    }

    fn remove(&mut self, outpoint: &OutPoint) {
        if self.set.remove(outpoint) {
            self.order.retain(|existing| existing != outpoint);
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum SpentOutpointCheckOutcome {
    UntrackedOrLive,
    ConfirmedSpent,
    Inconclusive,
}

fn advance_cursor(latest: &mut Option<Cursor>, cursor: Cursor) {
    *latest = Some(match latest.take() {
        Some(existing) if existing > cursor => existing,
        _ => cursor,
    });
}

pub struct ExtendedGossipMessageStoreState<S, C> {
    announce_private_addr: bool,
    store: S,
    gossip_actor: ActorRef<GossipActorMessage>,
    channel_update_limiter: ChannelUpdateLimiter,
    latest_remote_broadcast_timestamp: Arc<AtomicU64>,
    chain_actor: ActorRef<CkbChainMessage>,
    chain_client: C,
    next_id: u64,
    output_ports: HashMap<u64, BroadcastMessageOutput>,
    // A map from peer pubkey to the messages that need to be saved.
    // Our own messages are always saved directly to the store.
    messages_to_be_saved: HashMap<Pubkey, HashSet<BroadcastMessage>>,
    // Bounded cache of channel outpoints already verified on-chain as spent
    // (StaleChannelAnnouncement), so dependent ChannelUpdates are also discarded
    // as stale and advance active-sync cursors without penalizing the peer.
    verified_spent_channel_outpoints: VerifiedSpentOutpoints,
    num_query_tasks_running: usize,
    querying_peers: HashSet<Pubkey>,
    dependency_query_retries: HashMap<(Pubkey, BroadcastMessage), DependencyQueryRetry>,
    // Preserve receive-time spacing and arrival order until a missing
    // announcement allows verification.
    uncharged_channel_updates: HashMap<(Pubkey, BroadcastMessage), DeferredUpdateReceipt>,
    next_deferred_update_sequence: u64,
}

#[derive(Clone, Copy)]
struct DeferredUpdateReceipt {
    received_at_ms: u64,
    // Break millisecond ties by arrival, not by the update's signed timestamp.
    sequence: u64,
}

#[derive(Default)]
struct DependencyQueryRetry {
    attempts: u8,
    next_at_ms: u64,
}

impl<S: GossipMessageStore + Clone, C: CkbChainClient + Clone>
    ExtendedGossipMessageStoreState<S, C>
{
    fn new(
        announce_private_addr: bool,
        inbound_channel_update: ChannelUpdateRateLimitConfig,
        store: S,
        gossip_actor: ActorRef<GossipActorMessage>,
        latest_remote_broadcast_timestamp: Arc<AtomicU64>,
        chain_actor: ActorRef<CkbChainMessage>,
        chain_client: C,
    ) -> Self {
        Self {
            announce_private_addr,
            store,
            gossip_actor,
            channel_update_limiter: inbound_channel_update.build_limiter(),
            latest_remote_broadcast_timestamp,
            chain_actor,
            chain_client,
            next_id: Default::default(),
            output_ports: Default::default(),
            messages_to_be_saved: Default::default(),
            verified_spent_channel_outpoints: Default::default(),
            num_query_tasks_running: 0,
            querying_peers: HashSet::new(),
            dependency_query_retries: HashMap::new(),
            uncharged_channel_updates: HashMap::new(),
            next_deferred_update_sequence: 0,
        }
    }

    async fn check_channel_update_for_spent_outpoint(
        &mut self,
        message: &BroadcastMessage,
        live_cell_cache: &mut HashMap<OutPoint, Option<bool>>,
    ) -> SpentOutpointCheckOutcome {
        let BroadcastMessage::ChannelUpdate(channel_update) = message else {
            return SpentOutpointCheckOutcome::UntrackedOrLive;
        };
        if channel_update.chain_hash != get_chain_hash()
            || channel_update.timestamp > max_acceptable_gossip_message_timestamp()
            || channel_update.signature.is_none()
            || !self
                .verified_spent_channel_outpoints
                .contains(&channel_update.channel_outpoint)
        {
            return SpentOutpointCheckOutcome::UntrackedOrLive;
        }
        // Revalidate cached spent outpoints against current CKB chain state before dropping a
        // ChannelUpdate or advancing the sync cursor: a reorganization may have restored the cell.
        let is_live = if let Some(&cached) = live_cell_cache.get(&channel_update.channel_outpoint) {
            cached
        } else {
            let result = self
                .chain_client
                .get_live_cell(channel_update.channel_outpoint.clone(), false)
                .await
                .ok()
                .map(|cell| cell.status == "live");
            live_cell_cache.insert(channel_update.channel_outpoint.clone(), result);
            result
        };
        match is_live {
            Some(false) => SpentOutpointCheckOutcome::ConfirmedSpent,
            Some(true) => {
                self.verified_spent_channel_outpoints
                    .remove(&channel_update.channel_outpoint);
                SpentOutpointCheckOutcome::UntrackedOrLive
            }
            None => SpentOutpointCheckOutcome::Inconclusive,
        }
    }

    fn remove_pending_channel_updates_for_outpoint(&mut self, outpoint: &OutPoint) {
        self.messages_to_be_saved.retain(|_, messages| {
            messages.retain(|msg| {
                !matches!(
                    msg,
                    BroadcastMessage::ChannelUpdate(cu) if &cu.channel_outpoint == outpoint
                )
            });
            !messages.is_empty()
        });
    }

    fn remove_pending_channel_updates_for_peer_outpoint(
        &mut self,
        peer: &Pubkey,
        outpoint: &OutPoint,
    ) {
        let Some(messages) = self.messages_to_be_saved.get_mut(peer) else {
            return;
        };
        messages.retain(|message| {
            !matches!(
                message,
                BroadcastMessage::ChannelUpdate(update) if &update.channel_outpoint == outpoint
            )
        });
        if messages.is_empty() {
            self.messages_to_be_saved.remove(peer);
        }
    }

    // Obtaining all the messages whose transitive dependencies are already available,
    // check their validity and then save valid messages to store and
    // return the list of saved messages that can be sent to the subscribers.
    async fn prune_messages_to_be_saved(&mut self) -> Vec<BroadcastMessageWithTimestamp> {
        self.charge_ready_deferred_channel_updates(None);
        let mut complete_messages = HashMap::<BroadcastMessage, Vec<Pubkey>>::new();
        for (peer, messages) in &self.messages_to_be_saved {
            for message in messages {
                if self.has_dependencies_available(message) {
                    complete_messages
                        .entry(message.clone())
                        .or_default()
                        .push(*peer);
                }
            }
        }

        let mut complete_messages = complete_messages.into_iter().collect::<Vec<_>>();
        complete_messages.sort_unstable_by(|(lhs, _), (rhs, _)| lhs.cmp(rhs));
        trace!(
            "Saving complete messages to the store: {:?}",
            &complete_messages
        );

        let mut verified_sorted_messages = Vec::with_capacity(complete_messages.len());

        // Clone data for concurrent verification, so we don't hold &mut self
        // while futures are in-flight (CAs need slow CKB RPCs).
        let store = self.store.clone();
        let chain_actor = self.chain_actor.clone();
        let chain_client = self.chain_client.clone();

        // Limit concurrent CKB RPC calls to avoid overwhelming the CKB node.
        let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CA_VERIFICATION));

        use futures::stream::{FuturesUnordered, StreamExt};
        let mut tasks = FuturesUnordered::new();

        for (message, peers) in complete_messages {
            if self.should_defer_message_verification(&message) {
                trace!(
                    "Keeping message pending until dependencies are persisted: {:?}",
                    &message
                );
                continue;
            }
            let peers = self.charge_deferred_channel_update(&message, peers);
            if peers.is_empty() {
                continue;
            }
            let store = store.clone();
            let chain_actor = chain_actor.clone();
            let chain_client = chain_client.clone();
            let permit = semaphore.clone();
            tasks.push(async move {
                let _permit = permit.acquire().await.unwrap();
                let result = verify_and_save_broadcast_message(
                    &message,
                    &store,
                    &chain_actor,
                    &chain_client,
                )
                .await;
                (message, peers, result)
            });
        }

        while let Some((message, peers, result)) = tasks.next().await {
            match result {
                Ok((verified_message, is_newly_applied)) => {
                    self.remove_pending_message(&message, &peers);
                    if let BroadcastMessage::ChannelAnnouncement(ca) = &message {
                        self.verified_spent_channel_outpoints
                            .remove(&ca.channel_outpoint);
                    }
                    if is_newly_applied {
                        self.latest_remote_broadcast_timestamp
                            .fetch_max(verified_message.cursor().timestamp, Ordering::AcqRel);
                        observe_applied_broadcast_message();
                        observe_applied_propagation_latency(&verified_message);
                    } else {
                        observe_duplicate_broadcast_message();
                    }
                    if is_newly_applied {
                        verified_sorted_messages.push(verified_message);
                    }
                }
                Err(
                    error @ VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                        _,
                        _,
                    ),
                ) => {
                    trace!(
                        "Deferring retry for message {:?} from peers {:?}: {:?}",
                        message,
                        peers,
                        error
                    );
                }
                Err(error) => {
                    self.remove_pending_message(&message, &peers);
                    if matches!(
                        error,
                        VerifyBroadcastMessageError::StaleChannelAnnouncement(_, _)
                    ) {
                        if let BroadcastMessage::ChannelAnnouncement(ca) = &message {
                            self.verified_spent_channel_outpoints
                                .insert(ca.channel_outpoint.clone());
                            self.remove_pending_channel_updates_for_outpoint(&ca.channel_outpoint);
                        }
                    }
                    observe_rejected_broadcast_message(error.rejected_broadcast_metrics_reason());
                    trace!(
                        "Failed to verify and save message {:?} from peers {:?}: {:?}",
                        message,
                        peers,
                        error
                    );
                    if let Some(violation) =
                        classify_verify_and_save_broadcast_message_error(&message, &error)
                    {
                        for peer in peers {
                            self.gossip_actor
                                .send_message(GossipActorMessage::MaliciousPeerFound {
                                    peer,
                                    violation,
                                })
                                .expect("gossip actor alive");
                        }
                    }
                }
            }
        }

        // After concurrent verification, some CUs may now have their CAs
        // available (just verified above). Re-check and process remaining.
        self.charge_ready_deferred_channel_updates(None);
        let mut recheck_complete = HashMap::<BroadcastMessage, Vec<Pubkey>>::new();
        for (peer, msgs) in &self.messages_to_be_saved {
            for msg in msgs {
                if self.has_dependencies_available(msg) {
                    recheck_complete.entry(msg.clone()).or_default().push(*peer);
                }
            }
        }
        let mut recheck_complete = recheck_complete.into_iter().collect::<Vec<_>>();
        recheck_complete.sort_unstable_by(|(lhs, _), (rhs, _)| lhs.cmp(rhs));
        for (message, peers) in recheck_complete {
            if self.should_defer_message_verification(&message) {
                continue;
            }
            let peers = self.charge_deferred_channel_update(&message, peers);
            if peers.is_empty() {
                continue;
            }
            match verify_and_save_broadcast_message(
                &message,
                &self.store,
                &self.chain_actor,
                &self.chain_client,
            )
            .await
            {
                Ok((verified_message, is_newly_applied)) => {
                    self.remove_pending_message(&message, &peers);
                    if is_newly_applied {
                        self.latest_remote_broadcast_timestamp
                            .fetch_max(verified_message.cursor().timestamp, Ordering::AcqRel);
                        observe_applied_broadcast_message();
                        observe_applied_propagation_latency(&verified_message);
                    } else {
                        observe_duplicate_broadcast_message();
                    }
                    if is_newly_applied {
                        verified_sorted_messages.push(verified_message);
                    }
                }
                Err(VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(_, _)) => {
                }
                Err(error) => {
                    self.remove_pending_message(&message, &peers);
                    observe_rejected_broadcast_message(error.rejected_broadcast_metrics_reason());
                    trace!(
                        "Failed to verify and save message {:?} from peers {:?}: {:?}",
                        message,
                        peers,
                        error
                    );
                    if let Some(violation) =
                        classify_verify_and_save_broadcast_message_error(&message, &error)
                    {
                        for peer in peers {
                            self.gossip_actor
                                .send_message(GossipActorMessage::MaliciousPeerFound {
                                    peer,
                                    violation,
                                })
                                .expect("gossip actor alive");
                        }
                    }
                }
            }
        }

        self.messages_to_be_saved
            .retain(|_, messages| !messages.is_empty());
        self.retain_active_dependency_retries();

        verified_sorted_messages
    }

    fn retain_active_dependency_retries(&mut self) {
        if !self.dependency_query_retries.is_empty() {
            let pending_announcements = self
                .messages_to_be_saved
                .values()
                .flatten()
                .filter_map(|message| match message {
                    BroadcastMessage::ChannelAnnouncement(announcement) => {
                        Some(announcement.channel_outpoint.clone())
                    }
                    _ => None,
                })
                .collect::<HashSet<_>>();
            let pending_messages = self
                .messages_to_be_saved
                .iter()
                .flat_map(|(peer, messages)| {
                    messages.iter().filter_map(move |message| {
                        matches!(message, BroadcastMessage::ChannelUpdate(_))
                            .then_some((peer, message))
                    })
                })
                .collect::<HashSet<_>>();
            let store = &self.store;
            self.dependency_query_retries.retain(|(peer, message), _| {
                let BroadcastMessage::ChannelUpdate(update) = message else {
                    return false;
                };
                pending_messages.contains(&(peer, message))
                    && !pending_announcements.contains(&update.channel_outpoint)
                    && store
                        .get_latest_channel_announcement(&update.channel_outpoint)
                        .is_none()
            });
        }
        self.uncharged_channel_updates.retain(|(peer, message), _| {
            self.messages_to_be_saved
                .get(peer)
                .is_some_and(|messages| messages.contains(message))
        });
    }

    fn charge_deferred_channel_update(
        &mut self,
        message: &BroadcastMessage,
        peers: Vec<Pubkey>,
    ) -> Vec<Pubkey> {
        let BroadcastMessage::ChannelUpdate(update) = message else {
            return peers;
        };
        peers
            .into_iter()
            .filter(|peer| {
                let Some(receipt) = self
                    .uncharged_channel_updates
                    .remove(&(*peer, message.clone()))
                else {
                    return true;
                };
                let decision = self.channel_update_limiter.try_acquire_decision(
                    &ChannelUpdateLimiterKey::new(
                        *peer,
                        update.channel_outpoint.clone(),
                        update.is_update_of_node_1(),
                    ),
                    receipt.received_at_ms,
                );
                if decision != ChannelUpdateLimitDecision::Allowed {
                    self.remove_pending_message(message, &[*peer]);
                    if decision == ChannelUpdateLimitDecision::PeerRateLimited {
                        self.gossip_actor
                            .send_message(GossipActorMessage::MaliciousPeerFound {
                                peer: *peer,
                                violation: GossipViolation::PolicyRejectedMessage,
                            })
                            .expect("gossip actor alive");
                    }
                    return false;
                }
                true
            })
            .collect()
    }

    fn charge_ready_deferred_channel_updates(&mut self, key: Option<&ChannelUpdateLimiterKey>) {
        if self.uncharged_channel_updates.is_empty() {
            return;
        }
        let candidates = if let Some(key) = key {
            // Direct admission only needs to inspect this peer's bounded pending backlog.
            self.messages_to_be_saved
                .get(&key.peer)
                .into_iter()
                .flatten()
                .filter_map(|message| {
                    let BroadcastMessage::ChannelUpdate(update) = message else {
                        return None;
                    };
                    if update.channel_outpoint != key.channel_outpoint
                        || update.is_update_of_node_1() != key.is_node1
                    {
                        return None;
                    }
                    self.uncharged_channel_updates
                        .get(&(key.peer, message.clone()))
                        .map(|receipt| (*receipt, key.peer, message.clone()))
                })
                .collect::<Vec<_>>()
        } else {
            self.uncharged_channel_updates
                .iter()
                .map(|((peer, message), receipt)| (*receipt, *peer, message.clone()))
                .collect::<Vec<_>>()
        };
        let mut ready = candidates
            .into_iter()
            .filter(|(_, peer, message)| {
                self.messages_to_be_saved
                    .get(peer)
                    .is_some_and(|messages| messages.contains(message))
                    && self.has_dependencies_available(message)
                    && !self.should_defer_message_verification(message)
            })
            .collect::<Vec<_>>();
        ready.sort_unstable_by_key(|(receipt, _, _)| (receipt.received_at_ms, receipt.sequence));
        for (_, peer, message) in ready {
            self.charge_deferred_channel_update(&message, vec![peer]);
        }
    }

    fn remove_pending_message(&mut self, message: &BroadcastMessage, peers: &[Pubkey]) {
        for peer in peers {
            if let Some(messages) = self.messages_to_be_saved.get_mut(peer) {
                messages.remove(message);
            }
        }
    }

    fn store_messages(&self, messages: &[BroadcastMessageWithTimestamp]) {
        for message in messages {
            match message {
                BroadcastMessageWithTimestamp::ChannelAnnouncement(
                    timestamp,
                    channel_announcement,
                ) => {
                    self.store
                        .save_channel_announcement(*timestamp, channel_announcement.clone());
                }
                BroadcastMessageWithTimestamp::ChannelUpdate(channel_update) => {
                    self.store.save_channel_update(channel_update.clone());
                }
                BroadcastMessageWithTimestamp::NodeAnnouncement(node_announcement) => {
                    self.store.save_node_announcement(node_announcement.clone());
                }
            }
        }
    }

    fn broadcast_messages(&self, messages: &[BroadcastMessageWithTimestamp]) {
        if messages.is_empty() {
            return;
        }

        for (id, subscription) in self.output_ports.iter() {
            let messages_to_send = messages
                .iter()
                .filter(|m| m.cursor() > subscription.filter)
                .cloned()
                .collect::<Vec<_>>();
            trace!(
                "Sending complete messages in memory to subscription #{}: number of messages = {}",
                id,
                messages_to_send.len()
            );
            for chunk in messages_to_send.chunks(MAX_NUM_OF_BROADCAST_MESSAGES as usize) {
                subscription
                    .output_port
                    .send(GossipMessageUpdates::new(chunk.to_vec()));
            }
        }
    }

    fn store_and_broadcast_messages(&mut self, messages: &[BroadcastMessageWithTimestamp]) {
        let new_messages = messages
            .iter()
            .filter(|message| {
                let broadcast: BroadcastMessage = (*message).clone().into();
                get_existing_newer_broadcast_message(&broadcast, &self.store).is_none()
            })
            .cloned()
            .collect::<Vec<_>>();
        let has_channel_announcement = new_messages.iter().any(|message| {
            matches!(
                message,
                BroadcastMessageWithTimestamp::ChannelAnnouncement(_, _)
            )
        });
        self.store_messages(messages);
        if has_channel_announcement {
            // Local publication can make older remote updates ready without an
            // active-sync channel page. Charge them before newer updates arrive.
            self.charge_ready_deferred_channel_updates(None);
        }
        self.broadcast_messages(&new_messages);
    }

    fn spawn_query_tasks(&mut self, myself: &ActorRef<ExtendedGossipMessageStoreMessage>) {
        if MAX_NUM_CONCURRENT_QUERY_TASKS == self.num_query_tasks_running {
            return;
        }
        let now_ms = now_timestamp_as_millis_u64();
        let peers_to_query = self
            .messages_to_be_saved
            .keys()
            .filter(|peer| {
                if self.querying_peers.contains(*peer) {
                    return false;
                }
                self.messages_to_be_saved.get(peer).is_some_and(|messages| {
                    messages.iter().any(|message| {
                        Self::message_requires_query(message)
                            && !self.has_dependencies_available(message)
                            && self
                                .dependency_query_retries
                                .get(&(**peer, message.clone()))
                                .is_none_or(|retry| now_ms >= retry.next_at_ms)
                    })
                })
            })
            .take(MAX_NUM_CONCURRENT_QUERY_TASKS - self.num_query_tasks_running)
            .cloned()
            .collect::<Vec<_>>();
        self.num_query_tasks_running += peers_to_query.len();

        for peer in peers_to_query {
            self.querying_peers.insert(peer);
            // Keep unresolved updates pending while querying. A partial response must not
            // discard updates whose channel announcements were omitted by frame packing.
            let incomplete_messages = self
                .messages_to_be_saved
                .get(&peer)
                .expect("peer is a key of hashmap")
                .iter()
                .filter(|message| {
                    Self::message_requires_query(message)
                        && !self.has_dependencies_available(message)
                        && self
                            .dependency_query_retries
                            .get(&(peer, (*message).clone()))
                            .is_none_or(|retry| now_ms >= retry.next_at_ms)
                })
                .cloned()
                .collect::<Vec<_>>();
            let gossip_actor = self.gossip_actor.clone();
            let myself = myself.clone();

            ractor::concurrency::spawn(async move {
                let mut is_success = true;
                let n_queries = incomplete_messages.len();
                let mut unresolved = incomplete_messages.clone();
                let mut attempted = HashSet::new();
                let mut batch_size = unresolved
                    .len()
                    .min(DEFAULT_NUM_OF_BROADCAST_MESSAGE as usize);
                'query_rounds: for _ in 0..MAX_DEPENDENCY_QUERY_ROUNDS {
                    if unresolved.is_empty() {
                        break;
                    }
                    let mut next_unresolved = Vec::new();
                    for messages in unresolved.chunks(batch_size) {
                        let mut queried_outpoints = HashSet::new();
                        let queries = messages
                            .iter()
                            .filter_map(|message| match message {
                                BroadcastMessage::ChannelUpdate(update)
                                    if queried_outpoints.insert(&update.channel_outpoint) =>
                                {
                                    Some(BroadcastMessageQuery {
                                        flags: BroadcastMessageQueryFlags::ChannelAnnouncement,
                                        channel_outpoint: update.channel_outpoint.clone(),
                                    })
                                }
                                _ => None,
                            })
                            .collect::<Vec<_>>();
                        attempted.extend(messages.iter().cloned());
                        observe_dependency_query_request(queries.len());
                        match call!(
                            gossip_actor,
                            GossipActorMessage::QueryBroadcastMessages,
                            peer,
                            queries
                        ) {
                            Ok(Ok(result)) => {
                                next_unresolved.extend(unresolved_dependency_messages(
                                    &result.messages,
                                    messages,
                                ));
                                if !result.messages.is_empty() {
                                    myself
                                        .send_message(
                                            ExtendedGossipMessageStoreMessage::SaveMessages(
                                                peer,
                                                result.messages,
                                            ),
                                        )
                                        .expect("actor alive");
                                }
                            }
                            Ok(Err(error)) => {
                                error!(
                                    "Failed to query messages from peer {:?}: {:?}",
                                    peer, error
                                );
                                is_success = false;
                                break 'query_rounds;
                            }
                            Err(error) => {
                                error!("Failed to send query to peer {:?}: {:?}", peer, error);
                                is_success = false;
                                break 'query_rounds;
                            }
                        }
                    }
                    if next_unresolved.len() == unresolved.len() {
                        // No dependency was returned. A smaller batch cannot
                        // make progress until the next task/backoff interval.
                        break;
                    }
                    unresolved = next_unresolved;
                    if batch_size == 1 {
                        break;
                    }
                    batch_size = (batch_size / 2).max(1).min(unresolved.len());
                }
                myself
                    .send_message(ExtendedGossipMessageStoreMessage::QueryTaskDone(
                        QueryResult {
                            n_queries,
                            peer,
                            is_success,
                            attempted: attempted.into_iter().collect(),
                        },
                    ))
                    .expect("actor alive")
            });
        }
    }

    fn finish_dependency_query_task(&mut self, result: QueryResult) {
        let QueryResult {
            n_queries,
            peer,
            is_success,
            attempted,
        } = result;
        trace!(
            n_queries,
            peer = format!("{peer:?}"),
            is_success,
            "Querying task done"
        );
        self.num_query_tasks_running -= 1;
        self.querying_peers.remove(&peer);
        for message in &attempted {
            if self
                .messages_to_be_saved
                .get(&peer)
                .is_some_and(|messages| {
                    messages.contains(message) && !self.has_dependencies_available(message)
                })
            {
                let retry = self
                    .dependency_query_retries
                    .entry((peer, message.clone()))
                    .or_default();
                retry.attempts = retry.attempts.saturating_add(1);
                retry.next_at_ms = now_timestamp_as_millis_u64()
                    .saturating_add(DEPENDENCY_QUERY_RETRY_DELAY.as_millis() as u64);
                if retry.attempts >= MAX_DEPENDENCY_QUERY_TASKS_PER_PEER {
                    let expired = self.expire_unresolved_dependency_messages(
                        &peer,
                        std::slice::from_ref(message),
                    );
                    debug!(
                        peer = format!("{peer:?}"),
                        expired, "Expired channel update after dependency queries were exhausted"
                    );
                }
            }
        }
        self.retain_active_dependency_retries();
    }

    fn get_channel_announcement(&self, outpoint: &OutPoint) -> Option<ChannelAnnouncement> {
        self.store
            .get_latest_channel_announcement(outpoint)
            .map(|(_, m)| m)
            .or_else(|| self.get_channel_announcement_in_memory(outpoint))
    }

    fn get_channel_announcement_in_memory(
        &self,
        outpoint: &OutPoint,
    ) -> Option<ChannelAnnouncement> {
        self.messages_to_be_saved
            .values()
            .flatten()
            .find_map(|m| match m {
                BroadcastMessage::ChannelAnnouncement(channel_announcement)
                    if &channel_announcement.channel_outpoint == outpoint =>
                {
                    Some(channel_announcement.clone())
                }
                _ => None,
            })
    }

    fn pending_channel_update_count_for_peer(&self, peer: &Pubkey) -> usize {
        self.messages_to_be_saved
            .get(peer)
            .map(|messages| {
                messages
                    .iter()
                    .filter(|message| Self::message_requires_query(message))
                    .count()
            })
            .unwrap_or_default()
    }

    fn pending_channel_update_count(&self) -> usize {
        self.messages_to_be_saved
            .values()
            .flatten()
            .filter(|message| Self::message_requires_query(message))
            .count()
    }

    fn expire_unresolved_dependency_messages(
        &mut self,
        peer: &Pubkey,
        attempted: &[BroadcastMessage],
    ) -> usize {
        let unresolved = self
            .messages_to_be_saved
            .get(peer)
            .into_iter()
            .flatten()
            .filter(|message| {
                attempted.contains(message)
                    && Self::message_requires_query(message)
                    && !self.has_dependencies_available(message)
            })
            .cloned()
            .collect::<Vec<_>>();
        for message in &unresolved {
            self.remove_pending_message(message, &[*peer]);
        }
        self.messages_to_be_saved
            .retain(|_, messages| !messages.is_empty());
        for message in &unresolved {
            self.dependency_query_retries
                .remove(&(*peer, message.clone()));
        }
        unresolved.len()
    }

    fn ensure_incomplete_backlog_capacity(
        &self,
        peer: &Pubkey,
        message: &BroadcastMessage,
    ) -> Result<(), GossipMessageProcessingError> {
        let peer_total_count = self
            .messages_to_be_saved
            .get(peer)
            .map_or(0, |messages| messages.len());
        if peer_total_count >= MAX_PENDING_GOSSIP_MESSAGES_PER_PEER {
            warn!(
                peer = format!("{peer:?}"),
                peer_total_count,
                peer_limit = MAX_PENDING_GOSSIP_MESSAGES_PER_PEER,
                "Dropping gossip message due to per-peer pending backlog cap"
            );
            return Err(GossipMessageProcessingError::IncompleteBacklogFull);
        }

        let global_total_count: usize = self
            .messages_to_be_saved
            .values()
            .map(|messages| messages.len())
            .sum();
        if global_total_count >= MAX_PENDING_GOSSIP_MESSAGES_TOTAL {
            warn!(
                peer = format!("{peer:?}"),
                global_total_count,
                global_limit = MAX_PENDING_GOSSIP_MESSAGES_TOTAL,
                "Dropping gossip message due to global pending backlog cap"
            );
            return Err(GossipMessageProcessingError::GlobalBacklogFull);
        }

        if !Self::message_requires_query(message) || self.has_dependencies_available(message) {
            return Ok(());
        }

        let peer_count = self.pending_channel_update_count_for_peer(peer);
        if peer_count >= MAX_INCOMPLETE_GOSSIP_MESSAGES_PER_PEER {
            warn!(
                peer = format!("{peer:?}"),
                peer_count,
                peer_limit = MAX_INCOMPLETE_GOSSIP_MESSAGES_PER_PEER,
                "Dropping incomplete gossip message due to per-peer backlog cap"
            );
            return Err(GossipMessageProcessingError::IncompleteBacklogFull);
        }

        let total_count = self.pending_channel_update_count();
        if total_count >= MAX_INCOMPLETE_GOSSIP_MESSAGES_TOTAL {
            warn!(
                peer = format!("{peer:?}"),
                total_count,
                total_limit = MAX_INCOMPLETE_GOSSIP_MESSAGES_TOTAL,
                "Dropping incomplete gossip message due to global backlog cap"
            );
            return Err(GossipMessageProcessingError::GlobalBacklogFull);
        }

        Ok(())
    }

    async fn insert_message_to_be_saved_list(
        &mut self,
        pubkey: &Pubkey,
        message: &BroadcastMessage,
    ) -> Result<InsertMessageStatus, GossipMessageProcessingError> {
        let msg_chain_hash = match message {
            BroadcastMessage::NodeAnnouncement(msg) => msg.chain_hash,
            BroadcastMessage::ChannelAnnouncement(msg) => msg.chain_hash,
            BroadcastMessage::ChannelUpdate(msg) => msg.chain_hash,
        };
        if msg_chain_hash != get_chain_hash() {
            return Err(GossipMessageProcessingError::ProcessingError(format!(
                "Invalid chain hash: expected {:?}, got {:?}",
                get_chain_hash(),
                msg_chain_hash
            )));
        }

        // Reject before adding to the pending queue, not only when the queue is
        // later verified. The backlog caps count messages rather than bytes.
        if let BroadcastMessage::NodeAnnouncement(announcement) = message {
            let encoded_len = node_announcement_encoded_len(announcement);
            if encoded_len > MAX_NODE_ANNOUNCEMENT_BYTES {
                return Err(GossipMessageProcessingError::OversizedNodeAnnouncement(
                    encoded_len,
                ));
            }
        }
        if let BroadcastMessage::ChannelAnnouncement(announcement) = message {
            let encoded_len = channel_announcement_encoded_len(announcement);
            if encoded_len > MAX_CHANNEL_ANNOUNCEMENT_BYTES {
                return Err(GossipMessageProcessingError::OversizedChannelAnnouncement(
                    encoded_len,
                ));
            }
        }

        if let Some(existing_messages) = self.messages_to_be_saved.get(pubkey) {
            if existing_messages.contains(message) {
                return Ok(InsertMessageStatus::Duplicate);
            }
        }

        let duplicate_from_other_peer = self
            .messages_to_be_saved
            .iter()
            .any(|(peer, messages)| peer != pubkey && messages.contains(message));

        if let Some(timestamp) = message.timestamp() {
            let max_acceptable_gossip_message_timestamp = max_acceptable_gossip_message_timestamp();
            if timestamp > max_acceptable_gossip_message_timestamp {
                return Err(GossipMessageProcessingError::MessageTooNew(
                    timestamp,
                    max_acceptable_gossip_message_timestamp,
                ));
            }
        }

        if let Some(existing_message) = get_existing_newer_broadcast_message(message, &self.store) {
            if &BroadcastMessage::from(existing_message.clone()) != message {
                return Err(GossipMessageProcessingError::NewerMessageSaved(
                    existing_message,
                ));
            } else {
                return Ok(InsertMessageStatus::Duplicate);
            }
        }

        if let BroadcastMessage::NodeAnnouncement(announcement) = &message {
            self.validate_node_announcement_addresses(announcement)?;
        }

        self.ensure_incomplete_backlog_capacity(pubkey, message)?;

        trace!(
            "New gossip message saved to memory: peer {:?}, message {:?}",
            pubkey,
            message
        );
        if matches!(message, BroadcastMessage::ChannelUpdate(_))
            && (!self.has_dependencies_available(message)
                || self.should_defer_message_verification(message))
        {
            let receipt = DeferredUpdateReceipt {
                received_at_ms: now_timestamp_as_millis_u64(),
                sequence: self.next_deferred_update_sequence,
            };
            self.next_deferred_update_sequence += 1;
            self.uncharged_channel_updates
                .insert((*pubkey, message.clone()), receipt);
        }
        self.messages_to_be_saved
            .entry(*pubkey)
            .or_default()
            .insert(message.clone());
        Ok(if duplicate_from_other_peer {
            InsertMessageStatus::InsertedDuplicate
        } else {
            InsertMessageStatus::Inserted
        })
    }

    fn validate_node_announcement_addresses(
        &self,
        announcement: &NodeAnnouncement,
    ) -> Result<(), GossipMessageProcessingError> {
        let expected_peer_id =
            PeerId::from_public_key(&super::types::pubkey_to_tentacle(announcement.node_id));
        for addr in &announcement.addresses {
            for proto in addr.iter() {
                if let Protocol::P2P(ref peer_id_bytes) = proto {
                    if peer_id_bytes.as_ref() != expected_peer_id.as_bytes() {
                        return Err(GossipMessageProcessingError::ProcessingError(
                            "NodeAnnouncement address /p2p does not match node_id".to_string(),
                        ));
                    }
                }
            }
        }
        if !self.announce_private_addr
            && !announcement
                .addresses
                .iter()
                .any(crate::utils::is_addr_reachable)
        {
            return Err(GossipMessageProcessingError::ProcessingError(
                "private address node announcement".to_string(),
            ));
        }
        Ok(())
    }

    fn cursor_for_known_message(&self, message: &BroadcastMessage) -> Option<Cursor> {
        match message {
            BroadcastMessage::ChannelAnnouncement(channel_announcement) => self
                .store
                .get_latest_channel_announcement(&channel_announcement.channel_outpoint)
                .map(|(timestamp, _)| {
                    Cursor::new(
                        timestamp,
                        BroadcastMessageID::ChannelAnnouncement(
                            channel_announcement.channel_outpoint.clone(),
                        ),
                    )
                }),
            BroadcastMessage::ChannelUpdate(channel_update) => Some(Cursor::new(
                channel_update.timestamp,
                BroadcastMessageID::ChannelUpdate(channel_update.channel_outpoint.clone()),
            )),
            BroadcastMessage::NodeAnnouncement(node_announcement) => Some(Cursor::new(
                node_announcement.timestamp,
                BroadcastMessageID::NodeAnnouncement(node_announcement.node_id),
            )),
        }
    }

    async fn save_active_sync_messages(
        &mut self,
        peer: &Pubkey,
        messages: Vec<BroadcastMessage>,
    ) -> ActiveSyncSaveMessagesResult {
        // Only channel announcements can make a deferred update ready. Direct
        // admission charges older updates of the same key before a new update.
        if messages
            .iter()
            .any(|message| matches!(message, BroadcastMessage::ChannelAnnouncement(_)))
        {
            self.charge_ready_deferred_channel_updates(None);
        }
        let mut verified_messages = Vec::new();
        let mut result = None;
        let mut latest_validated_cursor = None;
        let now_ms = now_timestamp_as_millis_u64();

        let mut skipped_no_deps = 0usize;
        let mut skipped_deferred = 0usize;
        let mut skipped_ckb_deferred = 0usize;

        // First pass: insert messages into cache, check deps, collect
        // messages that are ready for verification.
        let mut to_verify: Vec<(BroadcastMessage, bool)> = Vec::with_capacity(messages.len());
        let mut deferred_channel_updates: Vec<ChannelUpdate> = Vec::new();
        let mut no_deps_channel_updates: Vec<ChannelUpdate> = Vec::new();
        let mut newly_confirmed_spent_outpoints: HashSet<OutPoint> = HashSet::new();
        let mut stored_channel_announcement = false;
        let mut live_cell_cache: HashMap<OutPoint, Option<bool>> = HashMap::new();

        for message in messages {
            match self
                .check_channel_update_for_spent_outpoint(&message, &mut live_cell_cache)
                .await
            {
                SpentOutpointCheckOutcome::ConfirmedSpent => {
                    self.remove_pending_message(&message, &[*peer]);
                    observe_rejected_broadcast_message("verify_stale_channel_announcement");
                    trace!(
                        "Dropping stale channel update {:?} for verified spent outpoint without penalizing peer {:?}",
                        message,
                        peer
                    );
                    if let BroadcastMessage::ChannelUpdate(channel_update) = &message {
                        advance_cursor(&mut latest_validated_cursor, channel_update.cursor());
                    }
                    continue;
                }
                SpentOutpointCheckOutcome::Inconclusive => {
                    skipped_ckb_deferred += 1;
                    warn!(
                        "Deferred active sync spent-outpoint revalidation for {:?} from peer {:?}",
                        message, peer
                    );
                    continue;
                }
                SpentOutpointCheckOutcome::UntrackedOrLive => {}
            }

            if !matches!(
                self.allow_inbound_remote_broadcast_message(peer, &message, now_ms),
                ChannelUpdateLimitDecision::Allowed
            ) {
                result = Some(ActiveSyncSaveMessagesResult::Pending);
                break;
            }

            match self.insert_message_to_be_saved_list(peer, &message).await {
                Ok(InsertMessageStatus::Inserted) => {
                    if !self.has_dependencies_available(&message) {
                        skipped_no_deps += 1;
                        observe_missing_dependency_message(broadcast_message_type(&message));
                        if let BroadcastMessage::ChannelUpdate(channel_update) = message {
                            no_deps_channel_updates.push(channel_update);
                        }
                        continue;
                    }
                    if self.should_defer_message_verification(&message) {
                        skipped_deferred += 1;
                        if let BroadcastMessage::ChannelUpdate(channel_update) = message {
                            deferred_channel_updates.push(channel_update);
                        }
                        continue;
                    }
                    to_verify.push((message, true));
                }
                Ok(InsertMessageStatus::InsertedDuplicate) => {
                    observe_duplicate_broadcast_message();
                    if !self.has_dependencies_available(&message) {
                        skipped_no_deps += 1;
                        observe_missing_dependency_message(broadcast_message_type(&message));
                        if let BroadcastMessage::ChannelUpdate(channel_update) = message {
                            no_deps_channel_updates.push(channel_update);
                        }
                        continue;
                    }
                    if self.should_defer_message_verification(&message) {
                        skipped_deferred += 1;
                        if let BroadcastMessage::ChannelUpdate(channel_update) = message {
                            deferred_channel_updates.push(channel_update);
                        }
                        continue;
                    }
                    to_verify.push((message, false));
                }
                Ok(InsertMessageStatus::Duplicate) => {
                    observe_duplicate_broadcast_message();
                    if get_existing_newer_broadcast_message(&message, &self.store).is_some() {
                        if let Some(cursor) = self.cursor_for_known_message(&message) {
                            advance_cursor(&mut latest_validated_cursor, cursor);
                        }
                        continue;
                    }
                    if !self.has_dependencies_available(&message) {
                        skipped_no_deps += 1;
                        observe_missing_dependency_message(broadcast_message_type(&message));
                        if let BroadcastMessage::ChannelUpdate(channel_update) = message {
                            no_deps_channel_updates.push(channel_update);
                        }
                        continue;
                    }
                    if self.should_defer_message_verification(&message) {
                        skipped_deferred += 1;
                        if let BroadcastMessage::ChannelUpdate(channel_update) = message {
                            deferred_channel_updates.push(channel_update);
                        }
                        continue;
                    }
                    to_verify.push((message, false));
                }
                Err(error @ GossipMessageProcessingError::NewerMessageSaved(_)) => {
                    observe_rejected_broadcast_message(error.rejected_broadcast_metrics_reason());
                    trace!("Failed to save message: {:?}, error: {:?}", message, error);
                    if let Some(cursor) = self.cursor_for_known_message(&message) {
                        advance_cursor(&mut latest_validated_cursor, cursor);
                    }
                    continue;
                }
                Err(error @ GossipMessageProcessingError::OversizedNodeAnnouncement(_)) => {
                    observe_rejected_broadcast_message(error.rejected_broadcast_metrics_reason());
                    // Older relays may carry valid announcements larger than our new local
                    // policy. Verify the signature before advancing the sync cursor, but do
                    // not penalize the relay for forwarding a formerly accepted message.
                    let violation = if let BroadcastMessage::NodeAnnouncement(announcement) =
                        &message
                    {
                        if announcement.verify() {
                            if announcement.timestamp <= max_acceptable_gossip_message_timestamp()
                                && self
                                    .validate_node_announcement_addresses(announcement)
                                    .is_ok()
                            {
                                advance_cursor(&mut latest_validated_cursor, announcement.cursor());
                                continue;
                            }
                            GossipViolation::PolicyRejectedMessage
                        } else {
                            GossipViolation::InvalidBroadcastMessage
                        }
                    } else {
                        GossipViolation::InvalidBroadcastMessage
                    };
                    self.gossip_actor
                        .send_message(GossipActorMessage::MaliciousPeerFound {
                            peer: *peer,
                            violation,
                        })
                        .expect("gossip actor alive");
                    result = Some(ActiveSyncSaveMessagesResult::Rejected(violation));
                    break;
                }
                Err(error @ GossipMessageProcessingError::OversizedChannelAnnouncement(_)) => {
                    observe_rejected_broadcast_message(error.rejected_broadcast_metrics_reason());
                    if let BroadcastMessage::ChannelAnnouncement(announcement) = &message {
                        self.remove_pending_channel_updates_for_peer_outpoint(
                            peer,
                            &announcement.channel_outpoint,
                        );
                    }
                    // An older peer may have accepted this funded CA, but it cannot be
                    // queried under our reply size limit. Abort this peer's sync rather
                    // than advancing past the CA and retrying its orphan updates.
                    // This is a compatibility mismatch, not a malicious-peer strike.
                    result = Some(ActiveSyncSaveMessagesResult::Rejected(
                        GossipViolation::PolicyRejectedMessage,
                    ));
                    break;
                }
                Err(error) => {
                    observe_rejected_broadcast_message(error.rejected_broadcast_metrics_reason());
                    trace!("Failed to save message: {:?}, error: {:?}", message, error);
                    if let Some(violation) = error.violation() {
                        self.gossip_actor
                            .send_message(GossipActorMessage::MaliciousPeerFound {
                                peer: *peer,
                                violation,
                            })
                            .expect("gossip actor alive");
                        result = Some(ActiveSyncSaveMessagesResult::Rejected(violation));
                    } else {
                        result = Some(ActiveSyncSaveMessagesResult::Pending);
                    }
                    break;
                }
            }
        }

        // Second pass: verify messages concurrently.
        if !to_verify.is_empty() {
            let store = self.store.clone();
            let chain_actor = self.chain_actor.clone();
            let chain_client = self.chain_client.clone();
            let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_CA_VERIFICATION));

            use futures::stream::{FuturesUnordered, StreamExt};
            let mut tasks = FuturesUnordered::new();

            for (message, is_inserted) in to_verify {
                if self
                    .charge_deferred_channel_update(&message, vec![*peer])
                    .is_empty()
                {
                    result = Some(ActiveSyncSaveMessagesResult::Pending);
                    break;
                }
                let store = store.clone();
                let chain_actor = chain_actor.clone();
                let chain_client = chain_client.clone();
                let permit = semaphore.clone();
                tasks.push(async move {
                    let _permit = permit.acquire().await.unwrap();
                    let r = verify_and_save_broadcast_message(
                        &message,
                        &store,
                        &chain_actor,
                        &chain_client,
                    )
                    .await;
                    (message, is_inserted, r)
                });
            }

            while let Some((message, is_inserted, verify_result)) = tasks.next().await {
                match verify_result {
                    Ok((verified_message, is_newly_applied)) => {
                        self.remove_pending_message(&message, &[*peer]);
                        if let BroadcastMessage::ChannelAnnouncement(ca) = &message {
                            stored_channel_announcement |= is_newly_applied;
                            self.verified_spent_channel_outpoints
                                .remove(&ca.channel_outpoint);
                        }
                        let cursor = verified_message.cursor();
                        advance_cursor(&mut latest_validated_cursor, cursor);
                        if is_newly_applied {
                            self.latest_remote_broadcast_timestamp
                                .fetch_max(verified_message.cursor().timestamp, Ordering::AcqRel);
                            observe_applied_broadcast_message();
                            observe_applied_propagation_latency(&verified_message);
                        } else {
                            observe_duplicate_broadcast_message();
                        }
                        if is_newly_applied {
                            verified_messages.push(verified_message);
                        }
                    }
                    Err(
                        error @ VerifyBroadcastMessageError::StaleChannelAnnouncement(timestamp, _),
                    ) => {
                        if is_inserted {
                            self.remove_pending_message(&message, &[*peer]);
                        }
                        if let BroadcastMessage::ChannelAnnouncement(ca) = &message {
                            self.verified_spent_channel_outpoints
                                .insert(ca.channel_outpoint.clone());
                            newly_confirmed_spent_outpoints.insert(ca.channel_outpoint.clone());
                            self.remove_pending_channel_updates_for_outpoint(&ca.channel_outpoint);
                        }
                        observe_rejected_broadcast_message(
                            error.rejected_broadcast_metrics_reason(),
                        );
                        trace!(
                            "Dropping stale channel announcement {:?} without penalizing peer {:?}: {:?}",
                            message,
                            peer,
                            error
                        );
                        let cursor =
                            BroadcastMessageWithTimestamp::from((message.clone(), timestamp))
                                .cursor();
                        advance_cursor(&mut latest_validated_cursor, cursor);
                    }
                    Err(
                        error
                        @ VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                            _,
                            _,
                        ),
                    ) => {
                        skipped_ckb_deferred += 1;
                        warn!(
                            "Deferred active sync CA verification for {:?}: {:?}",
                            message, error
                        );
                    }
                    Err(error) => {
                        if is_inserted {
                            self.remove_pending_message(&message, &[*peer]);
                        }
                        observe_rejected_broadcast_message(
                            error.rejected_broadcast_metrics_reason(),
                        );
                        trace!(
                            "Failed to verify and save message {:?}: {:?}",
                            message,
                            error
                        );
                        if let Some(violation) =
                            classify_verify_and_save_broadcast_message_error(&message, &error)
                        {
                            self.gossip_actor
                                .send_message(GossipActorMessage::MaliciousPeerFound {
                                    peer: *peer,
                                    violation,
                                })
                                .expect("gossip actor alive");
                            result = Some(ActiveSyncSaveMessagesResult::Rejected(violation));
                        } else {
                            result = Some(ActiveSyncSaveMessagesResult::Pending);
                        }
                        break;
                    }
                }
            }
        }

        if stored_channel_announcement {
            // Active sync verifies and stores CAs without a maintenance tick.
            // Preserve receipt order before a later page or peer update arrives.
            self.charge_ready_deferred_channel_updates(None);
        }

        for channel_update in deferred_channel_updates {
            if newly_confirmed_spent_outpoints.contains(&channel_update.channel_outpoint) {
                skipped_deferred = skipped_deferred.saturating_sub(1);
                observe_rejected_broadcast_message("verify_stale_channel_announcement");
                trace!(
                    "Dropping deferred stale channel update {:?} for newly confirmed spent outpoint without penalizing peer {:?}",
                    channel_update,
                    peer
                );
                advance_cursor(&mut latest_validated_cursor, channel_update.cursor());
            }
        }
        for channel_update in no_deps_channel_updates {
            if newly_confirmed_spent_outpoints.contains(&channel_update.channel_outpoint) {
                skipped_no_deps = skipped_no_deps.saturating_sub(1);
                observe_rejected_broadcast_message("verify_stale_channel_announcement");
                trace!(
                    "Dropping stale channel update {:?} for newly confirmed spent outpoint without penalizing peer {:?}",
                    channel_update,
                    peer
                );
                advance_cursor(&mut latest_validated_cursor, channel_update.cursor());
            }
        }

        self.broadcast_messages(&verified_messages);
        if let Some(ActiveSyncSaveMessagesResult::Rejected(violation)) = result {
            ActiveSyncSaveMessagesResult::Rejected(violation)
        } else if skipped_no_deps > 0 || skipped_deferred > 0 || skipped_ckb_deferred > 0 {
            ActiveSyncSaveMessagesResult::Pending
        } else {
            result.unwrap_or_else(|| {
                latest_validated_cursor
                    .map(ActiveSyncSaveMessagesResult::Validated)
                    .unwrap_or(ActiveSyncSaveMessagesResult::Pending)
            })
        }
    }

    fn has_dependencies_available(&self, message: &BroadcastMessage) -> bool {
        match message {
            BroadcastMessage::ChannelUpdate(channel_update) => self
                .get_channel_announcement(&channel_update.channel_outpoint)
                .is_some(),
            _ => true,
        }
    }

    fn should_defer_message_verification(&self, message: &BroadcastMessage) -> bool {
        match message {
            BroadcastMessage::ChannelUpdate(channel_update) => {
                self.store
                    .get_latest_channel_announcement(&channel_update.channel_outpoint)
                    .is_none()
                    && self
                        .get_channel_announcement_in_memory(&channel_update.channel_outpoint)
                        .is_some()
            }
            _ => false,
        }
    }

    fn message_requires_query(message: &BroadcastMessage) -> bool {
        matches!(message, BroadcastMessage::ChannelUpdate(_))
    }

    fn is_known_remote_message_replay(&self, peer: &Pubkey, message: &BroadcastMessage) -> bool {
        if self
            .messages_to_be_saved
            .get(peer)
            .is_some_and(|messages| messages.contains(message))
        {
            return true;
        }
        get_existing_broadcast_message(message, &self.store)
            .map(BroadcastMessage::from)
            .is_some_and(|existing| &existing == message)
    }

    fn allow_inbound_remote_broadcast_message(
        &mut self,
        peer: &Pubkey,
        message: &BroadcastMessage,
        now_ms: u64,
    ) -> ChannelUpdateLimitDecision {
        if self.is_known_remote_message_replay(peer, message) {
            return ChannelUpdateLimitDecision::Allowed;
        }

        let BroadcastMessage::ChannelUpdate(channel_update) = message else {
            return ChannelUpdateLimitDecision::Allowed;
        };

        // Perform cheap structural/existence checks before allocating rate-limiter state
        // so fabricated updates for unknown channels or invalid chain/timestamp/signature
        // cannot exhaust the ChannelUpdateLimiter table.
        if channel_update.chain_hash != get_chain_hash()
            || channel_update.timestamp > max_acceptable_gossip_message_timestamp()
            || channel_update.signature.is_none()
            || !self.has_dependencies_available(message)
        {
            return ChannelUpdateLimitDecision::Allowed;
        }

        let key = ChannelUpdateLimiterKey::new(
            *peer,
            channel_update.channel_outpoint.clone(),
            channel_update.is_update_of_node_1(),
        );
        // A previously received update must consume this key's budget first. If the
        // announcement is still awaiting verification, keep this update in the same
        // deferred sequence instead of charging it ahead of older arrivals.
        self.charge_ready_deferred_channel_updates(Some(&key));
        if self.should_defer_message_verification(message) {
            return ChannelUpdateLimitDecision::Allowed;
        }
        let decision = self
            .channel_update_limiter
            .try_acquire_decision(&key, now_ms);
        if decision != ChannelUpdateLimitDecision::Allowed {
            debug!(
                peer = format!("{peer:?}"),
                outpoint = ?channel_update.channel_outpoint,
                is_node1 = channel_update.is_update_of_node_1(),
                ?decision,
                "Dropping remote channel update due to gossip rate limiter"
            );
        }
        decision
    }
}

// An extended gossip message store actor that can handle more complex operations than a normal gossip message store.
// Major features are added to this actor:
// 1). It can stash lagged messages (messages arrived at this node out of order) as as to
// send them to the subscribers eventually.
// 2). It can manage the dependencies of the messages and save them to the store in the correct order,
// which means that the messages in the store is always consistent.
// 3). Used in ExtendedGossipMessageStore, we can subscribe to the updates of the store, which means that
// it is possible to get a consistent view of the store without loading all the messages from the store.
struct ExtendedGossipMessageStoreActor<S, C> {
    phantom: PhantomData<(S, C)>,
}

impl<S: GossipMessageStore + Clone, C: CkbChainClient + Clone>
    ExtendedGossipMessageStoreActor<S, C>
{
    fn new() -> Self {
        Self {
            phantom: Default::default(),
        }
    }
}

#[async_trait::async_trait]
impl<
        S: GossipMessageStore + Send + Sync + Clone + 'static,
        C: CkbChainClient + Send + Sync + Clone + 'static,
    > Actor for ExtendedGossipMessageStoreActor<S, C>
{
    type Msg = ExtendedGossipMessageStoreMessage;
    type State = ExtendedGossipMessageStoreState<S, C>;
    type Arguments = (
        Duration,
        bool,
        ChannelUpdateRateLimitConfig,
        S,
        ActorRef<GossipActorMessage>,
        Arc<AtomicU64>,
        ActorRef<CkbChainMessage>,
        C,
    );

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        (
            gossip_store_maintenance_interval,
            announce_private_addr,
            inbound_channel_update,
            store,
            gossip_actor,
            latest_remote_broadcast_timestamp,
            chain_actor,
            chain_client,
        ): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        myself.send_interval(gossip_store_maintenance_interval, || {
            ExtendedGossipMessageStoreMessage::Tick
        });
        Ok(ExtendedGossipMessageStoreState::new(
            announce_private_addr,
            inbound_channel_update,
            store,
            gossip_actor,
            latest_remote_broadcast_timestamp,
            chain_actor,
            chain_client,
        ))
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "ExtendedGossipMessageStoreActor",
            message.as_ref().to_string(),
            "fiber.extended_gossip_message_store_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            ExtendedGossipMessageStoreMessage::NewSubscription(cursor, load_history, reply) => {
                trace!(
                    "Creating subscription to the store updates with cursor {:?}",
                    cursor
                );
                let id = state.next_id;
                state.next_id += 1;
                let (tx, rx) = oneshot::channel();
                let output_port = Arc::new(OutputPort::default());
                if let Err(error) = reply.send((id, tx, Arc::clone(&output_port))) {
                    error!(
                        "Failed to send reply to new subscription (has the caller exited?): {:?}",
                        error
                    );
                    return Ok(());
                }
                rx.await.expect("receive notification");
                trace!(
                    "Loading messages from store for subscriber {}: subscription cursor {:?}",
                    id,
                    cursor
                );
                // Since the handling of LoadMessagesFromStore interleaves with the handling of Tick,
                // we may send the messages in an order that is different from both the dependency order
                // and the timestamp order. This means that we may send a ChannelUpdate while handling
                // Tick and later we will send the corresponding ChannelAnnouncement.
                // So the downstream consumer need to either cache some of the messages and wait for the
                // dependent messages to arrive or read the messages from the store directly.
                if load_history {
                    myself
                        .send_message(ExtendedGossipMessageStoreMessage::LoadMessagesFromStore(
                            id,
                            cursor.clone(),
                        ))
                        .expect("myself alive");
                }
                state.output_ports.insert(
                    id,
                    BroadcastMessageOutput::new(cursor, Arc::clone(&output_port)),
                );
            }

            ExtendedGossipMessageStoreMessage::UpdateSubscription(id, cursor, reply) => {
                trace!(
                    "Updating subscription to store updates for #{} with cursor {:?}",
                    id,
                    cursor
                );

                match cursor {
                    Some(cursor) => {
                        if let Some(output) = state.output_ports.get_mut(&id) {
                            output.filter = cursor;
                        }
                    }
                    _ => {
                        state.output_ports.remove(&id);
                    }
                }
                let _ = reply.send(());
            }

            ExtendedGossipMessageStoreMessage::LoadMessagesFromStore(id, cursor) => {
                let subscription = match state.output_ports.get_mut(&id) {
                    Some(output) => output,
                    // Subscriber has already unsubscribed, early return.
                    None => return Ok(()),
                };
                let messages = state
                    .store
                    .get_broadcast_messages(&cursor, DEFAULT_NUM_OF_BROADCAST_MESSAGE as usize);

                trace!(
                    "Loaded messages for subscription #{} with cursor {:?} (number of messages {:?})",
                    id,
                    cursor,
                    messages.len()
                );
                match messages.last() {
                    Some(m) => {
                        myself
                            .send_message(ExtendedGossipMessageStoreMessage::LoadMessagesFromStore(
                                id,
                                m.cursor(),
                            ))
                            .expect("actor alive");
                        subscription
                            .output_port
                            .send(GossipMessageUpdates::new(messages));
                    }
                    None => {
                        // We have finished initial loading.
                    }
                }
            }

            ExtendedGossipMessageStoreMessage::SaveMessages(peer, messages) => {
                let now_ms = now_timestamp_as_millis_u64();
                let mut live_cell_cache = HashMap::new();
                for message in messages {
                    if matches!(
                        state
                            .check_channel_update_for_spent_outpoint(
                                &message,
                                &mut live_cell_cache,
                            )
                            .await,
                        SpentOutpointCheckOutcome::ConfirmedSpent
                    ) {
                        state.remove_pending_message(&message, &[peer]);
                        observe_rejected_broadcast_message("verify_stale_channel_announcement");
                        trace!(
                            "Dropping passive stale channel update {:?} for verified spent outpoint without penalizing peer {:?}",
                            message,
                            peer
                        );
                        continue;
                    }
                    match state.allow_inbound_remote_broadcast_message(&peer, &message, now_ms) {
                        ChannelUpdateLimitDecision::Allowed => {}
                        ChannelUpdateLimitDecision::PeerRateLimited => {
                            state
                                .gossip_actor
                                .send_message(GossipActorMessage::MaliciousPeerFound {
                                    peer,
                                    violation: GossipViolation::PolicyRejectedMessage,
                                })
                                .expect("gossip actor alive");
                            continue;
                        }
                        ChannelUpdateLimitDecision::GlobalCapacityExceeded => {
                            continue;
                        }
                    }
                    match state.insert_message_to_be_saved_list(&peer, &message).await {
                        Ok(InsertMessageStatus::Inserted) => {
                            if !state.has_dependencies_available(&message) {
                                observe_missing_dependency_message(broadcast_message_type(
                                    &message,
                                ));
                            }
                        }
                        Ok(InsertMessageStatus::InsertedDuplicate) => {
                            observe_duplicate_broadcast_message();
                        }
                        Ok(InsertMessageStatus::Duplicate) => {
                            observe_duplicate_broadcast_message();
                        }
                        Err(error) => {
                            observe_rejected_broadcast_message(
                                error.rejected_broadcast_metrics_reason(),
                            );
                            trace!("Failed to save message: {:?}, error: {:?}", message, error);
                            if let Some(violation) = error.violation() {
                                state
                                    .gossip_actor
                                    .send_message(GossipActorMessage::MaliciousPeerFound {
                                        peer,
                                        violation,
                                    })
                                    .expect("gossip actor alive");
                            }
                        }
                    }
                }
            }

            ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages(peer, messages, reply) => {
                let result = state.save_active_sync_messages(&peer, messages).await;
                let _ = reply.send(result);
            }

            ExtendedGossipMessageStoreMessage::SaveAndBroadcastMessages(messages) => {
                state.store_and_broadcast_messages(&messages);
            }

            ExtendedGossipMessageStoreMessage::QueryTaskDone(result) => {
                state.finish_dependency_query_task(result);
            }

            ExtendedGossipMessageStoreMessage::Tick => {
                trace!(
                    "Gossip store maintenance ticked: #subscriptions = {},  #messages_to_be_saved = {}",
                    state.output_ports.len(),
                    state.messages_to_be_saved.values().map(|s| s.len()).sum::<usize>(),
                );

                // These are the messages that have complete dependencies and can be sent to the subscribers.
                let complete_messages = state.prune_messages_to_be_saved().await;
                state.broadcast_messages(&complete_messages);
                state.spawn_query_tasks(&myself);
            }
        }
        Ok(())
    }
}

pub struct QueryResult {
    n_queries: usize,
    peer: Pubkey,
    is_success: bool,
    attempted: Vec<BroadcastMessage>,
}

#[derive(AsRefStr)]
pub(crate) enum ExtendedGossipMessageStoreMessage {
    // A new subscription for gossip message updates. We will send a batch of messages to the subscriber
    // via the returned output port.
    NewSubscription(
        Cursor,
        bool,
        RpcReplyPort<(
            u64,
            oneshot::Sender<()>, // A channel to notify the subscriber that the subscription is ready.
            Arc<OutputPort<GossipMessageUpdates>>,
        )>,
    ),
    // Update the subscription. If this Option is None, the subscription will be cancelled.
    // Otherwise the new cursor will be used to filter the messages that are sent to the subscriber.
    UpdateSubscription(u64, Option<Cursor>, RpcReplyPort<()>),
    // Save new broadcast messages to the store. The messages will be first saved to the memory,
    // then if all the dependencies are met, they are periodically saved to the store and sent to the subscribers.
    SaveMessages(Pubkey, Vec<BroadcastMessage>),
    // Save messages received during active sync and reply with cursor advancement only after
    // the last message in the batch is validated or already known locally.
    SaveActiveSyncMessages(
        Pubkey,
        Vec<BroadcastMessage>,
        RpcReplyPort<ActiveSyncSaveMessagesResult>,
    ),
    // Save new messages to the store, and broadcast them to the subscribers immediately.
    // These messages will not be saved to the memory and wait for the dependencies to be met.
    // We normally use this variant to send our own messages to the subscribers.
    SaveAndBroadcastMessages(Vec<BroadcastMessageWithTimestamp>),
    // Send broadcast messages after the cursor to the subscriber specified in the u64 id.
    // This is normally called immediately after a new subscription is created. This is the time when
    // we need to send existing messages to the subscriber.
    LoadMessagesFromStore(u64, Cursor),
    QueryTaskDone(QueryResult),
    // A tick message that is sent periodically to check if there are any messages that are saved out of order.
    // If there are, we will send them to the subscribers.
    Tick,
}

pub(crate) struct GossipActorState<S> {
    store: ExtendedGossipMessageStore<S>,
    control: Option<ServiceAsyncControl>,
    network_actor: Option<ActorRef<NetworkActorMessage>>,
    peer_channel_index: PeerChannelIndex,
    policy: GossipPolicyState,
    // The number of targeted active syncing peers that we want to have.
    // Currently we will only start this many active syncing peers.
    num_targeted_active_syncing_peers: usize,
    // The number of outbound passive syncing peers that we want to have.
    // We only count outbound peers because the purpose of this number is to avoid eclipse attacks.
    // By maintaining a certain number of outbound passive syncing peers, we can ensure that we are
    // not isolated from the network.
    num_targeted_outbound_passive_syncing_peers: usize,
    next_request_id: u64,
    next_active_sync_id: u64,
    myself: ActorRef<GossipActorMessage>,
    delayed_outbound_messages: DelayedGossipMessageQueue,
    next_delayed_flush_at_ms: Option<u64>,
    query_reply_ports: HashMap<(Pubkey, u64), PendingQueryBroadcastMessages>,
    peer_states: HashMap<Pubkey, PeerState>,
    latest_remote_broadcast_timestamp: Arc<AtomicU64>,
}

impl<S> GossipActorState<S>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
{
    fn is_ready_for_passive_syncing(&self) -> bool {
        self.num_of_finished_active_syncing_peers() > 0
    }

    fn num_of_finished_active_syncing_peers(&self) -> usize {
        self.peer_states
            .values()
            .filter(|state| state.sync_status.is_finished_active_syncing())
            .count()
    }

    fn num_of_active_syncing_peers(&self) -> usize {
        self.peer_states
            .values()
            .filter(|state| state.sync_status.is_active_syncing())
            .count()
    }

    fn num_of_passive_syncing_peers(&self) -> usize {
        self.passive_syncing_peers().len()
    }

    fn num_of_outbound_passive_syncing_peers(&self) -> usize {
        self.outbound_passive_syncing_peers().len()
    }

    fn outbound_passive_syncing_peers(&self) -> Vec<Pubkey> {
        self.peer_states
            .iter()
            .filter_map(|(pubkey, state)| {
                (state.sync_status.is_passive_syncing() && state.session_type.is_outbound())
                    .then_some(*pubkey)
            })
            .collect()
    }

    fn passive_syncing_peers(&self) -> Vec<Pubkey> {
        self.peer_states
            .iter()
            .filter_map(|(pubkey, state)| state.sync_status.is_passive_syncing().then_some(*pubkey))
            .collect()
    }

    fn peers_to_start_active_syncing(&self) -> Vec<Pubkey> {
        let now_ms = now_timestamp_as_millis_u64();
        match self.num_targeted_active_syncing_peers.checked_sub(
            self.num_of_finished_active_syncing_peers() + self.num_of_active_syncing_peers(),
        ) {
            None => vec![],
            Some(num) => self
                .peer_states
                .iter()
                .filter(|(_, state)| state.sync_status.can_start_active_syncing(now_ms))
                .take(num)
                .map(|(pubkey, _)| pubkey)
                .cloned()
                .collect(),
        }
    }

    fn new_outbound_peers_to_start_passive_syncing(&self) -> Vec<Pubkey> {
        if !self.is_ready_for_passive_syncing() {
            return vec![];
        }
        match self
            .num_targeted_outbound_passive_syncing_peers
            .checked_sub(self.num_of_outbound_passive_syncing_peers())
        {
            None => vec![],
            Some(num) => self
                .peer_states
                .iter()
                .filter(|(_, state)| {
                    state.session_type.is_outbound()
                        && state.sync_status.can_start_passive_syncing()
                })
                .take(num)
                .map(|(pubkey, _)| pubkey)
                .cloned()
                .collect(),
        }
    }

    fn peers_to_start_passive_syncing(&self) -> Vec<Pubkey> {
        let mut peers = self.peers_to_start_mutual_passive_syncing();
        let mut selected = peers.iter().copied().collect::<HashSet<_>>();
        // A finished outbound peer that subscribed to us qualifies for both
        // lists. Sending two filters can reset its delivery cursor and replay
        // an already accepted frame.
        for peer in self.new_outbound_peers_to_start_passive_syncing() {
            if selected.insert(peer) {
                peers.push(peer);
            }
        }
        peers
    }

    fn peers_to_start_mutual_passive_syncing(&self) -> Vec<Pubkey> {
        if !self.is_ready_for_passive_syncing() {
            return vec![];
        }
        self.peer_states
            .iter()
            .filter(|(_, state)| {
                // A peer that has subscribed to us is a good candidate for passive syncing.
                // By mutual subscription, we can ensure that both us and the peer have the same set of messages.
                state.filter_processor.is_some() && state.sync_status.can_start_passive_syncing()
            })
            .map(|(pubkey, _)| *pubkey)
            .collect::<Vec<_>>()
    }

    async fn start_new_active_syncer(&mut self, pubkey: &Pubkey) {
        let safe_cursor = self.get_safe_cursor_to_start_syncing();
        let started_at = now_timestamp_as_millis_u64();
        let session_id = self
            .get_peer_session(pubkey)
            .expect("start active sync for connected peer");
        let sync_id = self.next_active_sync_id;
        self.next_active_sync_id += 1;
        let sync_actor = Actor::spawn_linked(
            Some(format!(
                "gossip syncing actor to peer {:?} supervised by {:?}",
                pubkey,
                self.myself.get_id()
            )),
            GossipSyncingActor::<S>::new(),
            (
                *pubkey,
                session_id,
                sync_id,
                self.myself.clone(),
                self.store.clone(),
                safe_cursor,
            ),
            self.myself.get_cell(),
        )
        .await
        .expect("start gossip syncing actor");

        self.peer_states
            .get_mut(pubkey)
            .expect("get peer state")
            .change_sync_status(PeerSyncStatus::ActiveGet(ActiveSyncSession {
                session_id,
                sync_id,
                actor: sync_actor.0,
                started_at_ms: started_at,
            }));
        observe_active_sync_started();
    }

    async fn start_passive_syncer(&mut self, pubkey: &Pubkey) {
        let cursor = self.get_safe_cursor_to_start_syncing();
        let filter = BroadcastMessagesFilter {
            chain_hash: get_chain_hash(),
            after_cursor: cursor.clone(),
        };

        match self.send_broadcast_message_filter(pubkey, filter).await {
            Ok(_) => {
                self.peer_states
                    .get_mut(pubkey)
                    .expect("get peer state")
                    .change_sync_status(PeerSyncStatus::PassiveFilter(cursor));
            }
            Err(e) => {
                error!(
                    "Failed to send BroadcastMessagesFilter to peer {:?}: {:?}",
                    pubkey, e
                );
            }
        }
    }

    async fn send_broadcast_message_filter(
        &mut self,
        pubkey: &Pubkey,
        filter: BroadcastMessagesFilter,
    ) -> crate::Result<()> {
        let message = GossipMessage::BroadcastMessagesFilter(filter);
        self.send_message_to_peer(pubkey, message).await?;
        Ok(())
    }

    fn is_peer_connected(&self, pubkey: &Pubkey) -> bool {
        self.peer_states.contains_key(pubkey)
    }

    fn get_store(&self) -> &S {
        self.store.get_store()
    }

    fn get_peer_session(&self, pubkey: &Pubkey) -> Option<SessionId> {
        self.peer_states.get(pubkey).map(|s| s.session_id)
    }

    // A cursor that is "safe" to start syncing from. By "safe" we mean that
    // the node is mostly having the messages that are newer than this cursor or the messages
    // before this cursor are not important for the node to sync with the network.
    // We will start syncing from this cursor to avoid syncing from the very beginning of the network.
    fn get_safe_cursor_to_start_syncing(&self) -> Cursor {
        let latest_cursor_timestamp = self
            .latest_remote_broadcast_timestamp
            .load(Ordering::Acquire);
        let safe_cursor_timestamp = latest_cursor_timestamp
            .saturating_sub(MAX_MISSING_BROADCAST_MESSAGE_TIMESTAMP_DRIFT.as_millis() as u64);
        let timestamp_after_considered_stale = now_timestamp_as_millis_u64()
            .saturating_sub(SOFT_BROADCAST_MESSAGES_CONSIDERED_STALE_DURATION.as_millis() as u64);
        let timestamp = max(safe_cursor_timestamp, timestamp_after_considered_stale);
        Cursor::new(timestamp, BroadcastMessageID::default())
    }

    fn get_control(&self) -> &ServiceAsyncControl {
        self.control.as_ref().expect("control exists")
    }

    async fn send_message_to_session(
        &self,
        session_id: SessionId,
        message: GossipMessage,
    ) -> crate::Result<()> {
        send_message_to_session(self.get_control(), session_id, message).await?;
        Ok(())
    }

    fn maybe_reserve_or_delay_outbound_message(
        &mut self,
        pubkey: &Pubkey,
        message: GossipMessage,
    ) -> Result<Option<GossipMessage>, OutboundAdmissionError> {
        let now_ms = now_timestamp_as_millis_u64();
        let decision = reserve_or_delay_outbound_message(
            &mut self.policy,
            &mut self.delayed_outbound_messages,
            pubkey,
            message,
            now_ms,
        )?;
        if decision.is_none() {
            self.schedule_next_delayed_flush();
        }
        Ok(decision)
    }

    async fn send_message_to_peer_without_budget(
        &self,
        pubkey: &Pubkey,
        message: GossipMessage,
    ) -> crate::Result<()> {
        match self.get_peer_session(pubkey) {
            Some(session_id) => self.send_message_to_session(session_id, message).await,
            None => Err(Error::PeerNotFound(*pubkey)),
        }
    }

    async fn send_message_to_peer(
        &mut self,
        pubkey: &Pubkey,
        message: GossipMessage,
    ) -> crate::Result<()> {
        let Some(message) = self
            .maybe_reserve_or_delay_outbound_message(pubkey, message)
            .map_err(|error| Error::InternalError(error.into()))?
        else {
            return Ok(());
        };
        self.send_message_to_peer_without_budget(pubkey, message)
            .await
    }

    fn schedule_next_delayed_flush(&mut self) {
        let Some(ready_at_ms) = self.delayed_outbound_messages.next_ready_at_ms() else {
            self.next_delayed_flush_at_ms = None;
            return;
        };
        if self
            .next_delayed_flush_at_ms
            .is_some_and(|scheduled_ms| scheduled_ms <= ready_at_ms)
        {
            return;
        }

        self.next_delayed_flush_at_ms = Some(ready_at_ms);
        let delay_ms = ready_at_ms.saturating_sub(now_timestamp_as_millis_u64());
        self.myself.send_after(Duration::from_millis(delay_ms), || {
            GossipActorMessage::FlushDelayedOutbound
        });
    }

    async fn flush_delayed_outbound_messages(&mut self) {
        self.next_delayed_flush_at_ms = None;
        let now_ms = now_timestamp_as_millis_u64();
        for delayed_message in self.delayed_outbound_messages.drain_ready(now_ms) {
            if let Err(error) = self
                .send_message_to_peer_without_budget(
                    &delayed_message.target,
                    delayed_message.message,
                )
                .await
            {
                self.policy.refund_outbound_message(
                    &delayed_message.target,
                    delayed_message.reserved_bytes,
                    now_ms,
                );
                match error {
                    Error::PeerNotFound(_) => {
                        trace!(
                            peer = format!("{:?}", delayed_message.target),
                            "Dropping delayed outbound gossip payload for disconnected peer"
                        );
                    }
                    other => {
                        error!(
                            "Failed to flush delayed gossip message to peer {:?}: {:?}",
                            delayed_message.target, other
                        );
                    }
                }
            }
        }
        self.schedule_next_delayed_flush();
    }

    fn should_disconnect_for_ban(&self, peer: &Pubkey) -> bool {
        self.is_peer_connected(peer) && !self.peer_channel_index.has_channels(peer)
    }

    async fn disconnect_banned_peer_if_needed(&self, peer: &Pubkey) {
        if !self.should_disconnect_for_ban(peer) {
            return;
        }
        let Some(network_actor) = self.network_actor.as_ref() else {
            return;
        };
        if let Err(error) = network_actor.send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(*peer, PeerDisconnectReason::Banned, None),
        )) {
            error!(
                "Failed to request disconnect for gossip-banned peer {:?}: {:?}",
                peer, error
            );
        }
    }

    async fn handle_malicious_peer_found(&mut self, peer: &Pubkey, violation: GossipViolation) {
        let now_ms = now_timestamp_as_millis_u64();
        let banned = self.policy.record_violation(peer, violation, now_ms);
        if banned || self.policy.is_banned(peer, now_ms) {
            self.disconnect_banned_peer_if_needed(peer).await;
        }
    }

    fn get_and_increment_request_id(&mut self) -> u64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn drop_delayed_outbound_messages_for_peer(&mut self, peer: &Pubkey, now_ms: u64) {
        for delayed_message in self.delayed_outbound_messages.remove_peer(peer) {
            self.policy.refund_outbound_message(
                &delayed_message.target,
                delayed_message.reserved_bytes,
                now_ms,
            );
        }
    }
}

fn outbound_gossip_message_cost(message: &GossipMessage) -> Option<u64> {
    match message {
        GossipMessage::BroadcastMessagesFilter(_)
        | GossipMessage::GetBroadcastMessages(_)
        | GossipMessage::QueryBroadcastMessages(_) => None,
        GossipMessage::BroadcastMessagesFilterResult(_)
        | GossipMessage::GetBroadcastMessagesResult(_)
        | GossipMessage::QueryBroadcastMessagesResult(_) => {
            Some(message.clone().to_molecule_bytes().len() as u64)
        }
    }
}

fn should_bypass_outbound_rate_limit_for_message(
    policy: &GossipPolicyState,
    pubkey: &Pubkey,
    message: &GossipMessage,
    now_ms: u64,
) -> bool {
    let Some(bytes) = outbound_gossip_message_cost(message) else {
        return false;
    };
    policy.should_bypass_oversized_outbound_message(pubkey, bytes, now_ms)
}

fn reserve_immediate_outbound_message_budget(
    policy: &mut GossipPolicyState,
    pubkey: &Pubkey,
    message: &GossipMessage,
    now_ms: u64,
) -> Option<u64> {
    let bytes = outbound_gossip_message_cost(message)?;
    Some(policy.reserve_outbound_message(pubkey, bytes, now_ms))
}

#[derive(Debug, thiserror::Error)]
enum OutboundAdmissionError {
    #[error("passive gossip frame is rate limited for {0} ms")]
    PassiveRateLimited(u64),
    #[error("delayed outbound gossip queue is full for peer")]
    PerPeerCount,
    #[error("delayed outbound gossip queue peer byte budget is full")]
    PerPeerBytes,
    #[error("delayed outbound gossip queue global byte budget is full")]
    GlobalBytes,
}

fn reserve_or_delay_outbound_message(
    policy: &mut GossipPolicyState,
    delayed_outbound_messages: &mut DelayedGossipMessageQueue,
    pubkey: &Pubkey,
    message: GossipMessage,
    now_ms: u64,
) -> Result<Option<GossipMessage>, OutboundAdmissionError> {
    let Some(bytes) = outbound_gossip_message_cost(&message) else {
        return Ok(Some(message));
    };

    if should_bypass_outbound_rate_limit_for_message(policy, pubkey, &message, now_ms) {
        // Preserve protocol progress for the first oversized payload after buckets refill. Once
        // debt exists, later oversized pages must respect the queued delay path.
        let reserved_delay_ms =
            reserve_immediate_outbound_message_budget(policy, pubkey, &message, now_ms)
                .expect("chargeable outbound message");
        trace!(
            peer = format!("{pubkey:?}"),
            bytes,
            delay_ms = reserved_delay_ms,
            "Bypassing outbound gossip rate limiter for single oversized payload"
        );
        return Ok(Some(message));
    }

    let delay_ms = policy.estimate_outbound_message_delay(pubkey, bytes, now_ms);
    if delay_ms == 0 {
        let reserved_delay_ms = policy.reserve_outbound_message(pubkey, bytes, now_ms);
        debug_assert_eq!(reserved_delay_ms, 0);
        return Ok(Some(message));
    }

    // The filter processor retains its pending frame until we actually send it. Keeping
    // passive frames out of the delayed queue leaves room for solicited GET/Query replies.
    if matches!(message, GossipMessage::BroadcastMessagesFilterResult(_)) {
        return Err(OutboundAdmissionError::PassiveRateLimited(delay_ms));
    }

    if delayed_outbound_messages.is_full_for_peer(pubkey) {
        trace!(
            peer = format!("{pubkey:?}"),
            bytes,
            delay_ms,
            "Rejecting delayed outbound gossip payload due to full per-peer queue"
        );
        return Err(OutboundAdmissionError::PerPeerCount);
    }

    if delayed_outbound_messages.exceeds_peer_byte_capacity(
        pubkey,
        bytes,
        policy.outbound_peer_delayed_byte_capacity(),
    ) {
        trace!(
            peer = format!("{pubkey:?}"),
            bytes,
            delay_ms,
            "Rejecting delayed outbound gossip payload due to full per-peer byte budget"
        );
        return Err(OutboundAdmissionError::PerPeerBytes);
    }

    if delayed_outbound_messages
        .exceeds_global_byte_capacity(bytes, policy.outbound_global_delayed_byte_capacity())
    {
        trace!(
            peer = format!("{pubkey:?}"),
            bytes,
            delay_ms,
            "Rejecting delayed outbound gossip payload due to full global byte budget"
        );
        return Err(OutboundAdmissionError::GlobalBytes);
    }

    let reserved_delay_ms = policy.reserve_outbound_message(pubkey, bytes, now_ms);
    debug_assert!(reserved_delay_ms >= delay_ms);
    let queued = delayed_outbound_messages.push(DelayedGossipMessage {
        target: *pubkey,
        message,
        reserved_bytes: bytes,
        ready_at_ms: now_ms.saturating_add(reserved_delay_ms),
    });
    debug_assert!(queued);

    trace!(
        peer = format!("{pubkey:?}"),
        bytes,
        delay_ms = reserved_delay_ms,
        "Delaying outbound gossip payload due to rate limiter"
    );
    Ok(None)
}

fn classify_verify_and_save_broadcast_message_error(
    message: &BroadcastMessage,
    error: &VerifyBroadcastMessageError,
) -> Option<GossipViolation> {
    match message {
        BroadcastMessage::ChannelAnnouncement(_)
            if matches!(
                error,
                VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(_, _)
                    | VerifyBroadcastMessageError::StaleChannelAnnouncement(_, _)
            ) =>
        {
            None
        }
        _ => Some(GossipViolation::InvalidBroadcastMessage),
    }
}

fn encode_gossip_message_for_frame(
    message: GossipMessage,
) -> crate::Result<molecule::bytes::Bytes> {
    let payload = message.to_molecule_bytes();
    let payload_len = payload.len();
    if payload_len > MAX_SERVICE_PROTOCOAL_DATA_SIZE {
        return Err(Error::InvalidParameter(format!(
            "Gossip message exceeds frame limit: {payload_len} bytes (max {MAX_SERVICE_PROTOCOAL_DATA_SIZE})"
        )));
    }
    Ok(payload)
}

async fn send_message_to_session(
    control: &ServiceAsyncControl,
    session_id: SessionId,
    message: GossipMessage,
) -> crate::Result<()> {
    let payload = encode_gossip_message_for_frame(message)?;
    let payload_len = payload.len();
    control
        .send_message_to(session_id, GOSSIP_PROTOCOL_ID, payload)
        .await?;
    observe_gossip_sent_bytes(payload_len);
    Ok(())
}

pub(crate) struct GossipProtocolHandle {
    actor: ActorRef<GossipActorMessage>,
    sender: Option<oneshot::Sender<ServiceAsyncControl>>,
}

fn get_existing_broadcast_message<S: GossipMessageStore>(
    message: &BroadcastMessage,
    store: &S,
) -> Option<BroadcastMessageWithTimestamp> {
    match message {
        BroadcastMessage::ChannelAnnouncement(channel_announcement) => store
            .get_latest_channel_announcement(&channel_announcement.channel_outpoint)
            .map(|(timestamp, channel_announcement)| {
                BroadcastMessageWithTimestamp::ChannelAnnouncement(timestamp, channel_announcement)
            }),
        BroadcastMessage::ChannelUpdate(channel_update) => store
            .get_latest_channel_update(
                &channel_update.channel_outpoint,
                channel_update.is_update_of_node_1(),
            )
            .map(|store_channel_update| {
                BroadcastMessageWithTimestamp::ChannelUpdate(store_channel_update)
            }),
        BroadcastMessage::NodeAnnouncement(node_announcement) => store
            .get_latest_node_announcement(&node_announcement.node_id)
            .map(|store_node_announcement| {
                BroadcastMessageWithTimestamp::NodeAnnouncement(store_node_announcement)
            }),
    }
}

fn get_existing_newer_broadcast_message<S: GossipMessageStore>(
    message: &BroadcastMessage,
    store: &S,
) -> Option<BroadcastMessageWithTimestamp> {
    get_existing_broadcast_message(message, store).and_then(|existing_message| {
        match message.cursor() {
            Some(cursor) if cursor > existing_message.cursor() => None,
            _ => Some(existing_message),
        }
    })
}

// Verify and save broadcast messages to the store.
// Note that we can't relialy verify a message until we have all the messages that it depends on.
// So this function should be called by the dependency order of the messages.
// E.g. channel updates depends on channel announcements to obtain the node public keys,
// so we should call this method to save and verify channel announcements before channel updates.
async fn verify_and_save_broadcast_message<S: GossipMessageStore>(
    message: &BroadcastMessage,
    store: &S,
    chain: &ActorRef<CkbChainMessage>,
    client: &impl CkbChainClient,
) -> Result<(BroadcastMessageWithTimestamp, bool), VerifyBroadcastMessageError> {
    let msg_chain_hash = match message {
        BroadcastMessage::NodeAnnouncement(msg) => msg.chain_hash,
        BroadcastMessage::ChannelAnnouncement(msg) => msg.chain_hash,
        BroadcastMessage::ChannelUpdate(msg) => msg.chain_hash,
    };
    if msg_chain_hash != get_chain_hash() {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Invalid chain hash: expected {:?}, got {:?}",
            get_chain_hash(),
            msg_chain_hash
        )));
    }

    let (timestamp, is_newly_applied) = match message {
        BroadcastMessage::ChannelAnnouncement(channel_announcement) => {
            let encoded_len = channel_announcement_encoded_len(channel_announcement);
            if encoded_len > MAX_CHANNEL_ANNOUNCEMENT_BYTES {
                return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                    "Channel announcement cannot fit a dependency query reply: {encoded_len} bytes (max {MAX_CHANNEL_ANNOUNCEMENT_BYTES})"
                )));
            }
            // Check store cache first to skip expensive CKB RPC calls for
            // already-known announcements.
            let already_saved = store
                .get_latest_channel_announcement(&channel_announcement.channel_outpoint)
                .is_some_and(|(_, existing)| existing == *channel_announcement);
            if already_saved {
                (0, false)
            } else {
                // Verify structural fields and all three signatures BEFORE issuing any CKB RPC
                // calls so unauthenticated announcements cannot amplify RPC load.
                verify_channel_announcement_signatures(channel_announcement)?;
                let on_chain_info =
                    get_channel_on_chain_info(channel_announcement.out_point(), chain, client)
                        .await?;
                let _ = verify_channel_announcement(channel_announcement, &on_chain_info, store)
                    .await?;
                if !on_chain_info.is_live {
                    return Err(VerifyBroadcastMessageError::StaleChannelAnnouncement(
                        on_chain_info.timestamp,
                        format!(
                            "Channel announcement funding cell is not live: {:?}",
                            channel_announcement.out_point()
                        ),
                    ));
                }
                store.save_channel_announcement(
                    on_chain_info.timestamp,
                    channel_announcement.clone(),
                );
                (on_chain_info.timestamp, true)
            }
        }
        BroadcastMessage::ChannelUpdate(channel_update) => {
            let already_saved = verify_channel_update(channel_update, store)?;
            if !already_saved {
                store.save_channel_update(channel_update.clone());
            }
            (channel_update.timestamp, !already_saved)
        }
        BroadcastMessage::NodeAnnouncement(node_announcement) => {
            let already_saved = verify_node_announcement(node_announcement, store)?;
            if !already_saved {
                store.save_node_announcement(node_announcement.clone());
            }
            (node_announcement.timestamp, !already_saved)
        }
    };
    Ok(((message.clone(), timestamp).into(), is_newly_applied))
}

async fn get_channel_tx(
    outpoint: &OutPoint,
    chain: &ActorRef<CkbChainMessage>,
    client: &impl CkbChainClient,
) -> Result<(TransactionView, Hash256), VerifyBroadcastMessageError> {
    // Wait for the tx to be available in test.
    //
    // In the payment test, channels are created first, then the funding
    // transactions are synchronized to all the mock ckb chain actors in all
    // nodes. Thus there is a time window that when the channel announcement
    // is broadcasted, the funding transaction is still unknown.
    #[cfg(any(test, feature = "bench"))]
    let _ = call_t!(
        chain,
        |callback| CkbChainMessage::CreateTxTracer(crate::ckb::CkbTxTracer {
            tx_hash: outpoint.tx_hash().into(),
            confirmations: 0,
            mask: crate::ckb::CkbTxTracingMask::all_flags(),
            watched_inputs: Vec::new(),
            callback,
        }),
        DEFAULT_CHAIN_ACTOR_TIMEOUT
    );
    #[cfg(not(any(test, feature = "bench")))]
    let _ = chain;

    match client.get_transaction(outpoint.tx_hash().unpack()).await {
        Ok(GetTxResponse {
            transaction: Some(tx),
            tx_status: TxStatus::Committed(_, block_hash, _),
        }) => Ok((tx, block_hash.into())),
        Ok(response) => Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Channel announcement transaction {:?} not committed: {:?}",
            &outpoint.tx_hash(),
            response.tx_status
        ))),
        Err(err) => Err(
            VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                outpoint.clone(),
                format!(
                    "funding transaction not found or not confirmed, result is: {:?}",
                    err
                ),
            ),
        ),
    }
}

async fn get_channel_on_chain_info(
    outpoint: &OutPoint,
    chain: &ActorRef<CkbChainMessage>,
    client: &impl CkbChainClient,
) -> Result<ChannelOnchainInfo, VerifyBroadcastMessageError> {
    match client.get_live_cell(outpoint.clone(), true).await {
        Ok(live) if live.status == "live" => {
            let cell = live.cell.ok_or_else(|| {
                VerifyBroadcastMessageError::InvalidParameter(format!(
                    "Live funding cell is missing cell data: {:?}",
                    outpoint
                ))
            })?;
            let block_hash = live.block_hash.ok_or_else(|| {
                VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                    outpoint.clone(),
                    format!("live funding cell has no block hash: {:?}", outpoint),
                )
            })?;
            let data = cell.data.ok_or_else(|| {
                VerifyBroadcastMessageError::InvalidParameter(format!(
                    "Live funding cell is missing output data: {:?}",
                    outpoint
                ))
            })?;
            let timestamp =
                get_channel_block_timestamp(outpoint, block_hash.into(), client).await?;
            Ok(ChannelOnchainInfo {
                timestamp,
                first_output: cell.output,
                first_output_data: ckb_types::packed::Bytes::from(data.content.as_bytes()),
                is_live: true,
            })
        }
        // CKB only returns `block_hash` for live cells. Keep the old transaction-based
        // path for spent/unknown cells so stale announcements still advance the cursor
        // to the block timestamp that created them.
        Ok(_) => get_channel_on_chain_info_from_tx(outpoint, chain, client).await,
        Err(err) => Err(
            VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                outpoint.clone(),
                format!(
                    "error while checking live cell status for {:?}: {:?}",
                    outpoint, err
                ),
            ),
        ),
    }
}

async fn get_channel_block_timestamp(
    outpoint: &OutPoint,
    block_hash: Hash256,
    client: &impl CkbChainClient,
) -> Result<u64, VerifyBroadcastMessageError> {
    match client.get_block_timestamp(block_hash).await {
        Ok(Some(timestamp)) => Ok(timestamp),
        Ok(None) => Err(
            VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                outpoint.clone(),
                format!("unable to find block timestamp for block {:?}", &block_hash),
            ),
        ),
        Err(err) => Err(
            VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                outpoint.clone(),
                format!(
                    "error while trying to obtain block {:?} timestamp: {:?}",
                    block_hash, err
                ),
            ),
        ),
    }
}

async fn get_channel_on_chain_info_from_tx(
    outpoint: &OutPoint,
    chain: &ActorRef<CkbChainMessage>,
    client: &impl CkbChainClient,
) -> Result<ChannelOnchainInfo, VerifyBroadcastMessageError> {
    let (tx, block_hash) = get_channel_tx(outpoint, chain, client).await?;
    let is_live = match client.get_live_cell(outpoint.clone(), false).await {
        Ok(cell) => cell.status == "live",
        Err(err) => {
            return Err(
                VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                    outpoint.clone(),
                    format!(
                        "error while checking live cell status for {:?}: {:?}",
                        outpoint, err
                    ),
                ),
            );
        }
    };
    let output_index: u32 = outpoint.index().unpack();
    let output_index = output_index as usize;
    let first_output = match tx.outputs().get(output_index) {
        None => {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "On-chain transaction found but output index {} out of range: {:?}",
                output_index, &outpoint
            )));
        }
        Some(output) => output.clone().into(),
    };

    let first_output_data = match tx.outputs_data().get(output_index) {
        None => {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "On-chain transaction found but output data at index {} missing: {:?}",
                output_index, &outpoint
            )));
        }
        Some(data) => data,
    };

    let timestamp: u64 = match client.get_block_timestamp(block_hash).await {
        Ok(Some(timestamp)) => timestamp,
        Ok(None) => {
            return Err(
                VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                    outpoint.clone(),
                    format!("unable to find block timestamp for block {:?}", &block_hash),
                ),
            );
        }
        Err(err) => {
            return Err(
                VerifyBroadcastMessageError::DeferredChannelAnnouncementVerification(
                    outpoint.clone(),
                    format!(
                        "error while trying to obtain block {:?} timestamp: {:?}",
                        block_hash, err
                    ),
                ),
            );
        }
    };

    Ok(ChannelOnchainInfo {
        timestamp,
        first_output,
        first_output_data,
        is_live,
    })
}

fn verify_channel_announcement_signatures(
    channel_announcement: &ChannelAnnouncement,
) -> Result<(), VerifyBroadcastMessageError> {
    let message = channel_announcement.message_to_sign();
    if channel_announcement.node1_id == channel_announcement.node2_id {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Channel announcement node had a channel with itself: {:?}",
            &channel_announcement
        )));
    }
    let (node1_signature, node2_signature, ckb_signature) = match (
        &channel_announcement.node1_signature,
        &channel_announcement.node2_signature,
        &channel_announcement.ckb_signature,
    ) {
        (Some(node1_signature), Some(node2_signature), Some(ckb_signature)) => {
            (node1_signature, node2_signature, ckb_signature)
        }
        _ => {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "Channel announcement message signature verification failed, some signatures are missing: {:?}",
                &channel_announcement
            )));
        }
    };

    if !node1_signature.verify(&channel_announcement.node1_id, &message) {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Channel announcement message signature verification failed for node 1: {:?}, message: {:?}, signature: {:?}, pubkey: {:?}",
            &channel_announcement,
            &message,
            &node1_signature,
            &channel_announcement.node1_id
        )));
    }

    if !node2_signature.verify(&channel_announcement.node2_id, &message) {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Channel announcement message signature verification failed for node 2: {:?}, message: {:?}, signature: {:?}, pubkey: {:?}",
            &channel_announcement,
            &message,
            &node2_signature,
            &channel_announcement.node2_id
        )));
    }

    if let Err(err) =
        SECP256K1.verify_schnorr(ckb_signature, &message, &channel_announcement.ckb_key)
    {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Channel announcement message signature verification failed for ckb: {:?}, message: {:?}, signature: {:?}, pubkey: {:?}, error: {:?}",
            &channel_announcement,
            &message,
            &ckb_signature,
            &channel_announcement.ckb_key,
            &err
        )));
    }

    Ok(())
}

// Verify the channel announcement message. If any error occurs, return the error.
// Otherwise, return the timestamp of the channel announcement and a bool value indicating if the
// the channel announcement is already saved to the store. If it is already saved, the bool value
// is true, otherwise it is false.
async fn verify_channel_announcement<S: GossipMessageStore>(
    channel_announcement: &ChannelAnnouncement,
    on_chain_info: &ChannelOnchainInfo,
    store: &S,
) -> Result<bool, VerifyBroadcastMessageError> {
    if let Some((_, announcement)) =
        store.get_latest_channel_announcement(&channel_announcement.channel_outpoint)
    {
        if announcement == *channel_announcement {
            return Ok(true);
        } else {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "Channel announcement message already exists but mismatched: {:?}, existing: {:?}",
                &channel_announcement, &announcement
            )));
        }
    }
    verify_channel_announcement_signatures(channel_announcement)?;

    let pubkey = channel_announcement.ckb_key.serialize();
    let pubkey_hash = &blake2b_256(pubkey.as_slice())[0..20];

    let output = &on_chain_info.first_output;
    let expected_funding_lock = crate::ckb::contracts::get_script_by_contract(
        crate::ckb::contracts::Contract::FundingLock,
        pubkey_hash,
    );
    let actual_lock: ckb_types::packed::Script = output.lock.clone().into();
    if actual_lock != expected_funding_lock {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "On-chain transaction found but funding lock script mismatched: on chain lock {:?}, expected {:?} (pubkey {})",
            &actual_lock,
            &expected_funding_lock,
            hex::encode(pubkey),
        )));
    }
    let capacity: u128 = u64::from(output.capacity).into();
    match &channel_announcement.udt_type_script {
        Some(announced_udt_script) => {
            match &output.type_ {
                Some(on_chain_script) => {
                    let on_chain_packed: ckb_types::packed::Script = on_chain_script.clone().into();
                    if &on_chain_packed != announced_udt_script {
                        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                            "UDT type script mismatch: announced {:?}, on-chain {:?}",
                            announced_udt_script, on_chain_packed
                        )));
                    }
                }
                None => {
                    return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                        "UDT channel announcement but output has no type script: {:?}",
                        &channel_announcement.channel_outpoint
                    )));
                }
            }
            let data = on_chain_info.first_output_data.raw_data();
            if data.len() < 16 {
                return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                    "UDT output data too short for amount: {} bytes, expected at least 16",
                    data.len()
                )));
            }
            let udt_amount = u128::from_le_bytes(data[..16].try_into().expect("infallible"));
            if channel_announcement.capacity != udt_amount {
                return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                    "Announced UDT capacity {} does not match on-chain UDT amount {}",
                    channel_announcement.capacity, udt_amount
                )));
            }
        }
        None => {
            if channel_announcement.capacity > capacity {
                return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                    "On-chain transaction found but capacity mismatched: on chain capacity {:?} smaller than annoucned channel capacity {:?}",
                    &output.capacity, &channel_announcement.capacity
                )));
            }
        }
    }

    Ok(false)
}

// Verify the signature of the channel update message. If there is any error, an error will be returned.
// Else if the channel update is already saved to the store, true will be returned.
// Otherwise false will be returned. The caller may use this value to determine if the channel update
// message should be saved to the store.
fn verify_channel_update<S: GossipMessageStore>(
    channel_update: &ChannelUpdate,
    store: &S,
) -> Result<bool, VerifyBroadcastMessageError> {
    if channel_update.tlc_fee_proportional_millionths > u64::MAX as u128 {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Channel update fee rate exceeds u64::MAX: {}, channel update: {:?}",
            channel_update.tlc_fee_proportional_millionths, &channel_update
        )));
    }
    if let Some(BroadcastMessageWithTimestamp::ChannelUpdate(existing)) =
        store.get_broadcast_message_with_cursor(&channel_update.cursor())
    {
        if existing == *channel_update {
            return Ok(true);
        } else {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "Channel update message already exists but mismatched: {:?}, existing: {:?}",
                &channel_update, &existing
            )));
        }
    }
    let message = channel_update.message_to_sign();

    let signature = match channel_update.signature {
        Some(ref signature) => signature,
        None => {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "Channel update message signature verification failed (signature not found): {:?}",
                &channel_update
            )));
        }
    };
    match store.get_latest_channel_announcement(&channel_update.channel_outpoint) {
        Some((_, channel_announcement)) => {
            let pubkey = if channel_update.is_update_of_node_1() {
                channel_announcement.node1_id
            } else {
                channel_announcement.node2_id
            };
            if !signature.verify(&pubkey, &message) {
                return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                    "Channel update message signature verification failed (invalid signature): {:?}",
                    &channel_update
                )));
            }
            Ok(false)
        }
        None => {
            // It is possible that the channel update message is received before the channel announcement message.
            // In this case, we should temporarily store the channel update message and verify it later
            // when the channel announcement message is received.
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "Channel announcement message not found for channel update message: {:?}",
                &channel_update.channel_outpoint
            )));
        }
    }
}

// Verify the signature of the node announcement message. If there is any error, an error will be returned.
// Else if the node announcement is already saved to the store, true will be returned.
// Otherwise false will be returned. The caller may use this value to determine if the node announcement
// message should be saved to the store.
fn verify_node_announcement<S: GossipMessageStore>(
    node_announcement: &NodeAnnouncement,
    store: &S,
) -> Result<bool, VerifyBroadcastMessageError> {
    let encoded_len = node_announcement_encoded_len(node_announcement);
    if encoded_len > MAX_NODE_ANNOUNCEMENT_BYTES {
        return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
            "Node announcement is too large: {encoded_len} bytes (max {MAX_NODE_ANNOUNCEMENT_BYTES})"
        )));
    }
    if let Some(BroadcastMessageWithTimestamp::NodeAnnouncement(announcement)) =
        store.get_broadcast_message_with_cursor(&node_announcement.cursor())
    {
        if announcement == *node_announcement {
            return Ok(true);
        } else {
            return Err(VerifyBroadcastMessageError::InvalidParameter(format!(
                "Node announcement message already exists but mismatched: {:?}, existing: {:?}",
                &node_announcement, &announcement
            )));
        }
    }
    if !node_announcement.verify() {
        Err(VerifyBroadcastMessageError::InvalidParameter(
            "Node announcement message signature verification failed".to_string(),
        ))
    } else {
        Ok(false)
    }
}

#[allow(clippy::too_many_arguments)]
impl GossipProtocolHandle {
    pub(crate) fn new(
        actor: ActorRef<GossipActorMessage>,
        sender: oneshot::Sender<ServiceAsyncControl>,
    ) -> Self {
        Self {
            actor,
            sender: Some(sender),
        }
    }

    pub(crate) fn actor(&self) -> &ActorRef<GossipActorMessage> {
        &self.actor
    }

    pub(crate) fn create_meta(self) -> ProtocolMeta {
        MetaBuilder::new()
            .id(GOSSIP_PROTOCOL_ID)
            .codec(move || {
                Box::new(
                    length_delimited::Builder::new()
                        .max_frame_length(MAX_SERVICE_PROTOCOAL_DATA_SIZE)
                        .new_codec(),
                )
            })
            .service_handle(move || {
                let handle = Box::new(self);
                ProtocolHandle::Callback(handle)
            })
            .build()
    }
}
#[async_trait::async_trait]
impl<S, C> Actor for GossipActor<S, C>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    type Msg = GossipActorMessage;
    type State = GossipActorState<S>;
    type Arguments = (
        Option<Pubkey>,
        oneshot::Receiver<ServiceAsyncControl>,
        oneshot::Sender<ExtendedGossipMessageStore<S>>,
        Duration,
        Duration,
        Duration,
        bool,
        usize,
        usize,
        GossipPolicyConfig,
        S,
        ActorRef<CkbChainMessage>,
        C,
        Option<ActorRef<NetworkActorMessage>>,
        PeerChannelIndex,
    );

    async fn pre_start(
        &self,
        myself: ActorRef<Self::Msg>,
        (
            local_pubkey,
            rx,
            tx,
            network_maintenance_interval,
            store_maintenance_interval,
            store_prune_interval,
            announce_private_addr,
            num_targeted_active_syncing_peers,
            num_targeted_outbound_passive_syncing_peers,
            policy,
            store,
            chain_actor,
            chain_client,
            network_actor,
            peer_channel_index,
        ): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        let latest_remote_broadcast_timestamp = Arc::new(AtomicU64::new(
            get_latest_startup_broadcast_message_cursor(&store, local_pubkey.as_ref()).timestamp,
        ));
        let store = ExtendedGossipMessageStore::new(
            store_maintenance_interval,
            announce_private_addr,
            policy.inbound_channel_update.clone(),
            store,
            myself.clone(),
            latest_remote_broadcast_timestamp.clone(),
            chain_actor.clone(),
            chain_client.clone(),
            myself.get_cell(),
        )
        .await;
        if tx.send(store.clone()).is_err() {
            panic!("failed to send store to the caller");
        }

        let cloned_myself = myself.clone();
        ractor::concurrency::spawn(async move {
            match rx.await {
                Ok(control) => {
                    if let Err(error) =
                        cloned_myself.send_message(GossipActorMessage::ReceivedControl(control))
                    {
                        error!(
                            "Failed to send ReceivedControl message to gossip actor: {:?}",
                            error
                        );
                    }
                }
                Err(_) => {
                    error!("Failed to receive control");
                }
            }
        });

        myself.send_interval(network_maintenance_interval, || {
            GossipActorMessage::TickNetworkMaintenance
        });
        myself.send_interval(store_prune_interval, || {
            let prune_duration = HARD_BROADCAST_MESSAGES_CONSIDERED_STALE_DURATION;
            let stale_timestamp =
                now_timestamp_as_millis_u64().saturating_sub(prune_duration.as_millis() as u64);
            GossipActorMessage::PruneStaleGossipMessages(stale_timestamp)
        });
        let delayed_outbound_messages =
            DelayedGossipMessageQueue::new(policy.outbound_delay_queue_capacity);
        let state = Self::State {
            store,
            control: Default::default(),
            network_actor,
            peer_channel_index,
            policy: GossipPolicyState::new(policy),
            num_targeted_active_syncing_peers,
            num_targeted_outbound_passive_syncing_peers,
            myself,
            next_request_id: Default::default(),
            next_active_sync_id: Default::default(),
            delayed_outbound_messages,
            next_delayed_flush_at_ms: Default::default(),
            query_reply_ports: Default::default(),
            peer_states: Default::default(),
            latest_remote_broadcast_timestamp,
        };
        Ok(state)
    }

    async fn handle_supervisor_evt(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: SupervisionEvent,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            SupervisionEvent::ActorTerminated(who, _, _) => {
                debug!("{:?} terminated", who);
            }
            SupervisionEvent::ActorFailed(who, err) => {
                log_actor_failed(who, err);
            }
            _ => {}
        }
        Ok(())
    }

    async fn handle(
        &self,
        myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        let _handle_log_guard = ActorHandleLogGuard::new(
            "GossipActor",
            message.as_ref().to_string(),
            "fiber.gossip_actor",
            ACTOR_HANDLE_WARN_THRESHOLD_MS,
        );
        match message {
            GossipActorMessage::ReceivedControl(control) => {
                state.control = Some(control);
                // If peers have already connected before control was received,
                // immediately trigger network maintenance so we don't wait for
                // the next periodic tick (up to 60s) to start syncing.
                if !state.peer_states.is_empty() {
                    myself.send_message(GossipActorMessage::TickNetworkMaintenance)?;
                }
            }

            GossipActorMessage::PeerConnected(pubkey, session) => {
                if state.is_peer_connected(&pubkey) {
                    return Ok(());
                }
                state
                    .peer_states
                    .insert(pubkey, PeerState::new(session.id, session.ty));
                if state
                    .policy
                    .is_banned(&pubkey, now_timestamp_as_millis_u64())
                {
                    state.disconnect_banned_peer_if_needed(&pubkey).await;
                } else if state.control.is_some() {
                    // Immediately trigger network maintenance to start syncing with
                    // the new peer, rather than waiting for the next periodic
                    // TickNetworkMaintenance (up to 60s in production).
                    // This eliminates the initial gossip sync delay after connecting
                    // to a bootnode, which is critical for WASM nodes that need
                    // peer addresses from gossip data quickly.
                    // Only send the tick if control is already available; otherwise
                    // the tick will be sent from the ReceivedControl handler once
                    // control arrives (to avoid a panic in send_message_to_peer).
                    myself.send_message(GossipActorMessage::TickNetworkMaintenance)?;
                }
            }
            GossipActorMessage::PeerDisconnected(pubkey, _session) => {
                state.peer_states.remove(&pubkey);
                state.drop_delayed_outbound_messages_for_peer(
                    &pubkey,
                    now_timestamp_as_millis_u64(),
                );
                state.policy.remove_outbound_peer(&pubkey);
                state.schedule_next_delayed_flush();
            }
            GossipActorMessage::QueryBroadcastMessagesTimeout(peer, request_id) => {
                if let Some(pending) = state.query_reply_ports.remove(&(peer, request_id)) {
                    let _ = pending.reply.send(Err(GossipError::Timeout));
                }
            }
            GossipActorMessage::QueryBroadcastMessages(peer, queries, reply) => {
                if queries.is_empty() || queries.len() > MAX_NUM_OF_BROADCAST_MESSAGES as usize {
                    let _ = reply.send(Err(GossipError::InvalidRequest(format!(
                        "invalid query count {}",
                        queries.len()
                    ))));
                    return Ok(());
                }
                let id = state.get_and_increment_request_id();
                let requested_count = queries.len();
                match state
                    .send_message_to_peer(
                        &peer,
                        GossipMessage::QueryBroadcastMessages(QueryBroadcastMessages {
                            id,
                            chain_hash: get_chain_hash(),
                            queries,
                        }),
                    )
                    .await
                {
                    Err(error) => {
                        let _ = reply.send(Err(GossipError::FailedToSendMessage(error)));
                    }
                    Ok(_) => {
                        state.query_reply_ports.insert(
                            (peer, id),
                            PendingQueryBroadcastMessages {
                                requested_count,
                                reply,
                            },
                        );
                        myself.send_after(QUERY_BROADCAST_MESSAGES_TIMEOUT, move || {
                            GossipActorMessage::QueryBroadcastMessagesTimeout(peer, id)
                        });
                    }
                }
            }
            GossipActorMessage::TryBroadcastMessages(messages) => {
                trace!("Trying to broadcast message: {:?}", &messages);
                // A ready public channel publishes its CA and initial CU in one
                // batch. If the CA cannot be relayed, do not leave a CU whose
                // dependency no fresh peer can obtain. Standalone CUs still use
                // the existing deferred path when no CA was supplied here.
                let rejected_channel_announcements = messages
                    .iter()
                    .filter_map(|message| match message {
                        BroadcastMessageWithTimestamp::ChannelAnnouncement(_, announcement)
                            if channel_announcement_encoded_len(announcement)
                                > MAX_CHANNEL_ANNOUNCEMENT_BYTES =>
                        {
                            Some(announcement.channel_outpoint.clone())
                        }
                        _ => None,
                    })
                    .collect::<HashSet<_>>();
                let validated_messages: Vec<BroadcastMessageWithTimestamp> = messages
                    .into_iter()
                    .filter(|msg| match msg {
                        BroadcastMessageWithTimestamp::ChannelUpdate(channel_update) => {
                            // Verify signature when the announcement exists.
                            // When the announcement hasn't arrived yet, still allow
                            // the update through — the update originates from a
                            // payment onion error and dropping it would break routing
                            // (the update will reach us through normal gossip when
                            // the announcement is received for proper verification).
                            let store = state.store.get_store();
                            if store
                                .get_latest_channel_announcement(
                                    &channel_update.channel_outpoint,
                                )
                                .is_none()
                            {
                                if rejected_channel_announcements
                                    .contains(&channel_update.channel_outpoint)
                                {
                                    warn!(
                                        outpoint = ?channel_update.channel_outpoint,
                                        "Rejected local channel update with unqueryable announcement"
                                    );
                                    return false;
                                }
                                debug!(
                                    "Allowing ChannelUpdate from TryBroadcastMessages without announcement (deferred verification): {:?}",
                                    channel_update.channel_outpoint
                                );
                                return true;
                            }
                            match verify_channel_update(channel_update, store) {
                                Ok(_) => true,
                                Err(e) => {
                                    debug!(
                                        "Rejected unverified ChannelUpdate from TryBroadcastMessages: {:?}",
                                        e
                                    );
                                    false
                                }
                            }
                        }
                        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement) => {
                            let encoded_len = node_announcement_encoded_len(announcement);
                            if encoded_len > MAX_NODE_ANNOUNCEMENT_BYTES {
                                warn!(
                                    encoded_len,
                                    "Rejected oversized locally published node announcement"
                                );
                                false
                            } else {
                                true
                            }
                        }
                        BroadcastMessageWithTimestamp::ChannelAnnouncement(_, announcement) => {
                            let encoded_len = channel_announcement_encoded_len(announcement);
                            if encoded_len > MAX_CHANNEL_ANNOUNCEMENT_BYTES {
                                warn!(
                                    encoded_len,
                                    "Rejected unqueryable locally published channel announcement"
                                );
                                false
                            } else {
                                true
                            }
                        }
                    })
                    .collect();
                if !validated_messages.is_empty() {
                    state
                        .store
                        .actor
                        .send_message(ExtendedGossipMessageStoreMessage::SaveAndBroadcastMessages(
                            validated_messages,
                        ))
                        .expect("store actor alive");
                }
            }
            GossipActorMessage::UpdatePeerFilter(pubkey, cursor) => {
                self.update_peer_filter(state, &pubkey, &cursor, myself)
                    .await;
            }

            GossipActorMessage::TickNetworkMaintenance => {
                state.policy.prune_bans(now_timestamp_as_millis_u64());
                trace!(
                    "Gossip network maintenance ticked, current state: num of peers: {}, num of finished syncing peers: {}, num of active syncing peers: {}, num of passive syncing peers: {}",
                    state.peer_states.len(),
                    state.num_of_finished_active_syncing_peers(),
                    state.num_of_active_syncing_peers(),
                    state.num_of_passive_syncing_peers(),
                );
                for peer in state.peers_to_start_active_syncing() {
                    state.start_new_active_syncer(&peer).await;
                }

                for peer in state.peers_to_start_passive_syncing() {
                    state.start_passive_syncer(&peer).await;
                }
            }

            GossipActorMessage::FlushDelayedOutbound => {
                state.flush_delayed_outbound_messages().await;
            }

            GossipActorMessage::PruneStaleGossipMessages(stale_timestamp) => {
                if stale_timestamp == 0 {
                    return Ok(());
                }
                let store = state.store.get_store().clone();

                // TODO: we will iterate over all the channel timestamps here even if they are not stale.
                for (outpoint, timestamps) in store.get_channel_timestamps_iter() {
                    let max_timestamp = timestamps.into_iter().max().unwrap_or_default();
                    if max_timestamp < stale_timestamp {
                        store.delete_broadcast_message(&Cursor::new(
                            timestamps[0],
                            BroadcastMessageID::ChannelAnnouncement(outpoint.clone()),
                        ));
                        for channel_timestamp in &timestamps[1..] {
                            store.delete_broadcast_message(&Cursor::new(
                                *channel_timestamp,
                                BroadcastMessageID::ChannelUpdate(outpoint.clone()),
                            ));
                        }
                        store.delete_channel_timestamps(&outpoint);
                    }
                }
            }

            GossipActorMessage::ActiveSyncingFinished {
                peer,
                session_id,
                sync_id,
                cursor,
            } => {
                let Some(peer_state) = state.peer_states.get_mut(&peer) else {
                    return Ok(());
                };
                let PeerSyncStatus::ActiveGet(active_session) = &peer_state.sync_status else {
                    return Ok(());
                };
                if peer_state.session_id != session_id
                    || active_session.session_id != session_id
                    || active_session.sync_id != sync_id
                {
                    return Ok(());
                }
                let now = now_timestamp_as_millis_u64();
                observe_active_sync_completion(now.saturating_sub(active_session.started_at_ms));
                observe_active_sync_finished();
                peer_state.change_sync_status(PeerSyncStatus::FinishedActiveSyncing(
                    FinishedActiveSyncSession {
                        session_id,
                        sync_id,
                        finished_at_ms: now,
                        cursor,
                    },
                ));
                if let Some(network_actor) = &state.network_actor {
                    if let Err(error) = network_actor.send_message(NetworkActorMessage::new_event(
                        PublicNetworkEvent::InitialGraphSyncCompleted,
                    )) {
                        debug!("Failed to report completed graph sync: {error:?}");
                    }
                }
            }

            GossipActorMessage::ActiveSyncingAborted {
                peer,
                session_id,
                sync_id,
            } => {
                let Some(peer_state) = state.peer_states.get_mut(&peer) else {
                    return Ok(());
                };
                let PeerSyncStatus::ActiveGet(active_session) = &peer_state.sync_status else {
                    return Ok(());
                };
                if peer_state.session_id != session_id
                    || active_session.session_id != session_id
                    || active_session.sync_id != sync_id
                {
                    return Ok(());
                }
                let retry_after_ms = now_timestamp_as_millis_u64()
                    .saturating_add(ACTIVE_SYNC_FAILURE_RETRY_DELAY.as_millis() as u64);
                peer_state.change_sync_status(PeerSyncStatus::FailedActiveSyncing(retry_after_ms));
                myself.send_message(GossipActorMessage::TickNetworkMaintenance)?;
                std::mem::drop(myself.send_after(ACTIVE_SYNC_FAILURE_RETRY_DELAY, || {
                    GossipActorMessage::TickNetworkMaintenance
                }));
            }

            GossipActorMessage::MaliciousPeerFound { peer, violation } => {
                warn!("Malicious gossip peer found {:?}: {:?}", &peer, violation);
                state.handle_malicious_peer_found(&peer, violation).await;
            }

            GossipActorMessage::SendGossipMessage(GossipMessageWithTarget { target, message }) => {
                if let Err(error) = state.send_message_to_peer(&target, message).await {
                    error!(
                        "Failed to send gossip message to peer {:?}: {:?}",
                        target, error
                    );
                }
            }

            GossipActorMessage::SendPassiveGossipMessage(
                GossipMessageWithTarget { target, message },
                reply,
            ) => {
                let outcome = if state.get_peer_session(&target).is_none() {
                    PassiveSendOutcome::Disconnected
                } else {
                    match state.maybe_reserve_or_delay_outbound_message(&target, message) {
                        Ok(Some(message)) => {
                            match state
                                .send_message_to_peer_without_budget(&target, message)
                                .await
                            {
                                Ok(()) => PassiveSendOutcome::Accepted,
                                Err(Error::PeerNotFound(_)) => PassiveSendOutcome::Disconnected,
                                Err(error) => {
                                    warn!(peer = format!("{target:?}"), %error, "Failed to send passive gossip frame; retrying");
                                    PassiveSendOutcome::Retry
                                }
                            }
                        }
                        Ok(None) => PassiveSendOutcome::Retry,
                        Err(OutboundAdmissionError::PassiveRateLimited(delay_ms)) => {
                            PassiveSendOutcome::RetryAfter(Duration::from_millis(delay_ms))
                        }
                        Err(_) => PassiveSendOutcome::Retry,
                    }
                };
                let _ = reply.send(outcome);
            }

            GossipActorMessage::GossipMessageReceived(GossipMessageWithTarget {
                target: pubkey,
                message,
            }) => {
                let now_ms = now_timestamp_as_millis_u64();
                if state.policy.is_banned(&pubkey, now_ms) {
                    debug!(
                        peer = format!("{pubkey:?}"),
                        "Dropping gossip message from banned peer"
                    );
                    state.disconnect_banned_peer_if_needed(&pubkey).await;
                    return Ok(());
                }
                match message {
                    GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                        chain_hash,
                        after_cursor,
                    }) => {
                        if let Err(e) = check_chain_hash(&chain_hash) {
                            error!("Failed to check chain hash: {:?}", e);
                            return Ok(());
                        }
                        if after_cursor.is_max() {
                            info!(
                                "Received BroadcastMessagesFilter with max cursor from peer, stopping filter processor to {:?}",
                                pubkey
                            );
                            if let Some(peer_state) = state.peer_states.get_mut(&pubkey) {
                                if let Some(mut filter_processor) =
                                    peer_state.filter_processor.take()
                                {
                                    filter_processor
                                        .stop("peer unsubscribed with max cursor".to_string());
                                }
                            }
                            return Ok(());
                        }
                        self.update_peer_filter(state, &pubkey, &after_cursor, myself)
                            .await;
                    }
                    GossipMessage::BroadcastMessagesFilterResult(
                        BroadcastMessagesFilterResult { messages },
                    ) => {
                        if !is_valid_broadcast_message_result_len(
                            messages.len(),
                            MAX_NUM_OF_BROADCAST_MESSAGES as usize,
                        ) {
                            warn!(
                            "Received oversized BroadcastMessagesFilterResult from peer {:?}: messages = {}",
                            pubkey,
                            messages.len()
                        );
                            state
                                .handle_malicious_peer_found(
                                    &pubkey,
                                    GossipViolation::InvalidSyncResponse,
                                )
                                .await;
                            return Ok(());
                        }
                        observe_received_broadcast_messages(messages.len());
                        observe_received_propagation_latencies(&messages, GOSSIP_INGRESS_PASSIVE);
                        state
                            .store
                            .actor
                            .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
                                pubkey, messages,
                            ))
                            .expect("store actor alive");
                    }
                    GossipMessage::GetBroadcastMessages(get_broadcast_messages) => {
                        if let Err(e) = check_chain_hash(&get_broadcast_messages.chain_hash) {
                            error!("Failed to check chain hash: {:?}", e);
                            return Ok(());
                        }
                        if get_broadcast_messages.count == 0
                            || get_broadcast_messages.count > MAX_NUM_OF_BROADCAST_MESSAGES
                        {
                            warn!(
                                "Received GetBroadcastMessages with invalid count: {:?}",
                                get_broadcast_messages.count
                            );
                            return Ok(());
                        }
                        let id = get_broadcast_messages.id;
                        let result = GossipMessage::GetBroadcastMessagesResult(
                            bounded_get_broadcast_messages_result(
                                id,
                                state.get_store(),
                                &get_broadcast_messages.after_cursor,
                                get_broadcast_messages.count as usize,
                                outbound_batch_frame_limit(&state.policy),
                            ),
                        );
                        if let Err(error) = state.send_message_to_peer(&pubkey, result).await {
                            error!(
                                "Failed to send GetBroadcastMessagesResult to peer {:?}: {:?}",
                                pubkey, error
                            );
                        }
                    }
                    GossipMessage::GetBroadcastMessagesResult(result) => {
                        if !is_valid_broadcast_message_result_len(
                            result.messages.len(),
                            MAX_NUM_OF_BROADCAST_MESSAGES as usize,
                        ) {
                            warn!(
                            "Received oversized GetBroadcastMessagesResult from peer {:?}: messages = {}",
                            pubkey,
                            result.messages.len()
                        );
                            state
                                .handle_malicious_peer_found(
                                    &pubkey,
                                    GossipViolation::InvalidSyncResponse,
                                )
                                .await;
                            return Ok(());
                        }
                        observe_received_broadcast_messages(result.messages.len());
                        observe_received_propagation_latencies(
                            &result.messages,
                            GOSSIP_INGRESS_ACTIVE_GET,
                        );
                        let peer_state = state.peer_states.get(&pubkey);
                        if let Some(PeerState {
                            sync_status: PeerSyncStatus::ActiveGet(active_session),
                            ..
                        }) = peer_state
                        {
                            let _ = active_session
                                .actor
                                .send_message(GossipSyncingActorMessage::ResponseReceived(result));
                        } else {
                            warn!(
                                "Received GetBroadcastMessagesResult from peer {:?} in state {:?}",
                                pubkey, &peer_state
                            );
                        }
                    }
                    GossipMessage::QueryBroadcastMessages(QueryBroadcastMessages {
                        id,
                        chain_hash,
                        queries,
                    }) => {
                        if let Err(e) = check_chain_hash(&chain_hash) {
                            error!("Failed to check chain hash: {:?}", e);
                            return Ok(());
                        }
                        if queries.len() > MAX_NUM_OF_BROADCAST_MESSAGES as usize {
                            warn!(
                                "Received QueryBroadcastMessages with too many queries: {:?}",
                                queries.len()
                            );
                            return Ok(());
                        }
                        let result = GossipMessage::QueryBroadcastMessagesResult(
                            bounded_query_broadcast_messages_result(
                                id,
                                state.get_store(),
                                queries,
                                outbound_batch_frame_limit(&state.policy),
                            ),
                        );
                        if let Err(error) = state.send_message_to_peer(&pubkey, result).await {
                            error!(
                                "Failed to send QueryBroadcastMessagesResult to peer {:?}: {:?}",
                                pubkey, error
                            );
                        }
                    }
                    GossipMessage::QueryBroadcastMessagesResult(result) => {
                        let pending = state.query_reply_ports.remove(&(pubkey, result.id));
                        if let Some(pending) = pending {
                            if !is_valid_query_broadcast_messages_result(
                                &result,
                                pending.requested_count,
                            ) {
                                warn!(
                                "Received invalid QueryBroadcastMessagesResult from peer {:?}: messages = {}, missing_queries = {}, requested = {}",
                                pubkey,
                                result.messages.len(),
                                result.missing_queries.len(),
                                pending.requested_count
                            );
                                let _ = pending.reply.send(Err(GossipError::InvalidResponse(format!(
                                "invalid query result size: messages = {}, missing_queries = {}, requested = {}",
                                result.messages.len(),
                                result.missing_queries.len(),
                                pending.requested_count
                            ))));
                                state
                                    .handle_malicious_peer_found(
                                        &pubkey,
                                        GossipViolation::InvalidSyncResponse,
                                    )
                                    .await;
                                return Ok(());
                            }
                            observe_received_broadcast_messages(result.messages.len());
                            observe_received_propagation_latencies(
                                &result.messages,
                                GOSSIP_INGRESS_QUERY,
                            );
                            let _ = pending.reply.send(Ok(result));
                        } else {
                            warn!(
                            "Received QueryBroadcastMessagesResult from peer {:?} with unknown request id: {:?}",
                            pubkey, result.id
                        );
                        }
                    }
                }
            }
        }

        Ok(())
    }
}

#[tasync_trait]
impl ServiceProtocol for GossipProtocolHandle {
    async fn init(&mut self, context: &mut ProtocolContext) {
        let sender = self
            .sender
            .take()
            .expect("service control sender set and init called once");
        if sender.send(context.control().clone()).is_err() {
            panic!("Failed to send service control");
        }
    }

    async fn connected(&mut self, context: ProtocolContextMutRef<'_>, version: &str) {
        trace!(
            "proto id [{}] open on session [{}], address: [{}], type: [{:?}], version: {}",
            context.proto_id,
            context.session.id,
            context.session.address,
            context.session.ty,
            version
        );

        if let Some(remote_pubkey) = context.session.remote_pubkey.clone() {
            let _ = self.actor.send_message(GossipActorMessage::PeerConnected(
                super::types::pubkey_from_tentacle(remote_pubkey),
                context.session.clone(),
            ));
        } else {
            warn!("Peer connected without remote pubkey {:?}", context.session);
        }
    }

    async fn disconnected(&mut self, context: ProtocolContextMutRef<'_>) {
        trace!(
            "proto id [{}] close on session [{}], address: [{}], type: [{:?}]",
            context.proto_id,
            context.session.id,
            &context.session.address,
            &context.session.ty
        );

        match context.session.remote_pubkey.as_ref() {
            Some(remote_pubkey) => {
                let _ = self
                    .actor
                    .send_message(GossipActorMessage::PeerDisconnected(
                        super::types::pubkey_from_tentacle(remote_pubkey.clone()),
                        context.session.clone(),
                    ));
            }
            None => {
                debug!(
                    "Peer disconnected without remote pubkey {:?}",
                    context.session
                );
            }
        }
    }

    async fn received(&mut self, context: ProtocolContextMutRef<'_>, data: Bytes) {
        observe_gossip_received_bytes(data.len());
        let message = unwrap_or_return!(GossipMessage::from_molecule_slice(&data), "parse message");
        match context.session.remote_pubkey.as_ref() {
            Some(pubkey) => {
                let _ = self
                    .actor
                    .send_message(GossipActorMessage::GossipMessageReceived(
                        GossipMessageWithTarget {
                            target: super::types::pubkey_from_tentacle(pubkey.clone()),
                            message,
                        },
                    ));
            }
            None => {
                debug!(
                    "Received gossip message without remote pubkey {:?}",
                    context.session
                );
            }
        }
    }

    async fn notify(&mut self, _context: &mut ProtocolContext, _token: u64) {}
}
#[cfg(test)]
pub(crate) mod tests;
