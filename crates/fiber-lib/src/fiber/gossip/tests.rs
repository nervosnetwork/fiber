use super::*;
use crate::{
    ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient},
    fiber::{
        gossip_policy::{ByteRateLimitConfig, GossipBanConfig},
        types::ChannelUpdateChannelFlags,
    },
    store::Store,
    tests::{gen_utils::gen_rand_fiber_public_key, test_utils::get_test_root_actor},
    ChannelTestContext,
};
use ckb_types::prelude::{Builder, Pack};

#[derive(Clone)]
struct CountingGossipStore {
    inner: Store,
    channel_announcement_reads: Arc<AtomicU64>,
    tracked_channel_outpoint: Option<OutPoint>,
}

impl CountingGossipStore {
    fn new(inner: Store) -> Self {
        Self {
            inner,
            channel_announcement_reads: Arc::new(AtomicU64::new(0)),
            tracked_channel_outpoint: None,
        }
    }

    fn tracking_channel(inner: Store, outpoint: OutPoint) -> Self {
        Self {
            tracked_channel_outpoint: Some(outpoint),
            ..Self::new(inner)
        }
    }

    fn take_channel_announcement_reads(&self) -> u64 {
        self.channel_announcement_reads.swap(0, Ordering::SeqCst)
    }
}

impl GossipMessageStore for CountingGossipStore {
    fn get_broadcast_messages(
        &self,
        after_cursor: &Cursor,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp> {
        self.inner.get_broadcast_messages(after_cursor, limit)
    }

    fn get_broadcast_messages_reverse(
        &self,
        before_cursor: Option<&Cursor>,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp> {
        self.inner
            .get_broadcast_messages_reverse(before_cursor, limit)
    }

    fn get_broadcast_message_with_cursor(
        &self,
        cursor: &Cursor,
    ) -> Option<BroadcastMessageWithTimestamp> {
        self.inner.get_broadcast_message_with_cursor(cursor)
    }

    fn get_latest_broadcast_message_cursor(&self) -> Option<Cursor> {
        self.inner.get_latest_broadcast_message_cursor()
    }

    fn get_latest_channel_announcement_timestamp(&self, outpoint: &OutPoint) -> Option<u64> {
        if self
            .tracked_channel_outpoint
            .as_ref()
            .is_none_or(|tracked| tracked == outpoint)
        {
            self.channel_announcement_reads
                .fetch_add(1, Ordering::SeqCst);
        }
        self.inner
            .get_latest_channel_announcement_timestamp(outpoint)
    }

    fn get_latest_channel_update_timestamp(
        &self,
        outpoint: &OutPoint,
        is_node1: bool,
    ) -> Option<u64> {
        self.inner
            .get_latest_channel_update_timestamp(outpoint, is_node1)
    }

    fn get_latest_node_announcement_timestamp(&self, pk: &Pubkey) -> Option<u64> {
        self.inner.get_latest_node_announcement_timestamp(pk)
    }

    fn delete_broadcast_message(&self, cursor: &Cursor) {
        self.inner.delete_broadcast_message(cursor);
    }

    fn save_channel_announcement(&self, timestamp: u64, announcement: ChannelAnnouncement) {
        self.inner
            .save_channel_announcement(timestamp, announcement);
    }

    fn save_channel_update(&self, update: ChannelUpdate) {
        self.inner.save_channel_update(update);
    }

    fn save_node_announcement(&self, announcement: NodeAnnouncement) {
        self.inner.save_node_announcement(announcement);
    }

    fn get_channel_timestamps_iter(&self) -> impl IntoIterator<Item = (OutPoint, [u64; 3])> {
        self.inner.get_channel_timestamps_iter()
    }

    fn delete_channel_timestamps(&self, outpoint: &OutPoint) {
        self.inner.delete_channel_timestamps(outpoint);
    }
}

fn chargeable_response(id: u64) -> GossipMessage {
    GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
        id,
        messages: Vec::new(),
        missing_queries: vec![0, 1, 2],
    })
}

fn outbound_policy(global_burst_bytes: u64, peer_burst_bytes: u64) -> GossipPolicyState {
    GossipPolicyState::new(GossipPolicyConfig {
        ban: GossipBanConfig::default(),
        outbound_global: ByteRateLimitConfig {
            rate_bytes_per_sec: 1,
            burst_bytes: global_burst_bytes,
        },
        outbound_peer: ByteRateLimitConfig {
            rate_bytes_per_sec: 1,
            burst_bytes: peer_burst_bytes,
        },
        outbound_delay_queue_capacity: 16,
        inbound_channel_update: ChannelUpdateRateLimitConfig::default(),
    })
}

fn signed_node_announcement(feature_len: usize, timestamp: u64) -> NodeAnnouncement {
    let key = crate::gen_rand_fiber_private_key();
    signed_node_announcement_for_key(&key, feature_len, timestamp)
}

fn signed_node_announcement_for_key(
    key: &crate::fiber::Privkey,
    feature_len: usize,
    timestamp: u64,
) -> NodeAnnouncement {
    NodeAnnouncement::new_signed(
        "node".into(),
        crate::fiber::FeatureVector::from(vec![0; feature_len]),
        vec!["/dns4/example.com/tcp/8346"
            .parse()
            .expect("public-looking node address")],
        key,
        get_chain_hash(),
        timestamp,
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    )
}

struct MockPassiveSender;

struct MockPassiveSenderState {
    accepted: Arc<StdMutex<Vec<GossipMessage>>>,
    retried_third_frame: bool,
}

struct HoldPassiveSender;

struct HoldPassiveSenderState {
    accepted: Arc<StdMutex<Vec<GossipMessage>>>,
    accept_before_hold: usize,
    pending_send: Option<tokio::sync::oneshot::Sender<()>>,
    release_pending: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[async_trait::async_trait]
impl Actor for HoldPassiveSender {
    type Msg = GossipActorMessage;
    type State = HoldPassiveSenderState;
    type Arguments = (
        Arc<StdMutex<Vec<GossipMessage>>>,
        usize,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        (accepted, accept_before_hold, pending_send, release_pending): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(HoldPassiveSenderState {
            accepted,
            accept_before_hold,
            pending_send: Some(pending_send),
            release_pending: Some(release_pending),
        })
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::SendPassiveGossipMessage(frame, reply) = message {
            let outcome = if state.accepted.lock().expect("accepted frames lock").len()
                < state.accept_before_hold
            {
                state
                    .accepted
                    .lock()
                    .expect("accepted frames lock")
                    .push(frame.message);
                PassiveSendOutcome::Accepted
            } else if let Some(release_pending) = state.release_pending.take() {
                let _ = state
                    .pending_send
                    .take()
                    .expect("pending send signal")
                    .send(());
                let _ = release_pending.await;
                PassiveSendOutcome::Retry
            } else {
                state
                    .accepted
                    .lock()
                    .expect("accepted frames lock")
                    .push(frame.message);
                PassiveSendOutcome::Accepted
            };
            let _ = reply.send(outcome);
        }
        Ok(())
    }
}

#[tokio::test]
async fn test_ready_outbound_mutual_peer_is_selected_once_for_passive_sync() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (service, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store,
        chain_actor,
        MockCkbChainClient::new(chain_state),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let gossip_actor = gossip_handle.actor().clone();
    let peer = gen_rand_fiber_public_key();
    let filter_processor = PeerFilterProcessor::new(
        service.extended_store.clone(),
        peer,
        Cursor::default(),
        gossip_actor.clone(),
        MAX_SERVICE_PROTOCOAL_DATA_SIZE,
    )
    .await
    .expect("start peer filter processor");
    let session_id = SessionId::new(1);
    let mut peer_state = PeerState::new(session_id, SessionType::Outbound);
    peer_state.filter_processor = Some(filter_processor);
    peer_state.sync_status = PeerSyncStatus::FinishedActiveSyncing(FinishedActiveSyncSession {
        session_id,
        sync_id: 1,
        finished_at_ms: now_timestamp_as_millis_u64(),
        cursor: Cursor::default(),
    });
    let mut peer_states = HashMap::new();
    peer_states.insert(peer, peer_state);

    let state = GossipActorState {
        store: service.extended_store,
        control: None,
        network_actor: None,
        peer_channel_index: PeerChannelIndex::default(),
        policy: GossipPolicyState::default(),
        num_targeted_active_syncing_peers: 1,
        num_targeted_outbound_passive_syncing_peers: 1,
        next_request_id: 0,
        next_active_sync_id: 0,
        myself: gossip_actor,
        delayed_outbound_messages: DelayedGossipMessageQueue::new(16),
        next_delayed_flush_at_ms: None,
        query_reply_ports: HashMap::new(),
        peer_states,
        latest_remote_broadcast_timestamp: Arc::new(AtomicU64::new(0)),
    };

    assert_eq!(state.peers_to_start_passive_syncing(), vec![peer]);
}

#[tokio::test]
async fn test_peer_filter_rebuilds_pending_frame_for_late_write() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (service, _) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor,
        MockCkbChainClient::new(chain_state),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let now = now_timestamp_as_millis_u64();
    let already_accepted = signed_node_announcement(100, now - 4);
    let pending = signed_node_announcement(100, now - 3);
    let late = signed_node_announcement(100, now - 2);
    let later_pending = signed_node_announcement(100, now - 1);
    for announcement in [&already_accepted, &pending, &later_pending] {
        store.save_node_announcement(announcement.clone());
    }
    let frame_limit =
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(vec![
            BroadcastMessage::NodeAnnouncement(already_accepted.clone()),
        ]))
        .to_molecule_bytes()
        .len();

    let accepted = Arc::new(StdMutex::new(Vec::new()));
    let (first_send_tx, first_send_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (sender, _) = Actor::spawn(
        None,
        HoldPassiveSender,
        (accepted.clone(), 1, first_send_tx, release_rx),
    )
    .await
    .expect("start passive sender");
    let (filter, _) = Actor::spawn(
        None,
        PeerFilterActor {
            store: service.extended_store.clone(),
            peer: gen_rand_fiber_public_key(),
            gossip_actor: sender,
            frame_limit,
        },
        Cursor::default(),
    )
    .await
    .expect("start peer filter");
    tokio::time::timeout(Duration::from_secs(3), first_send_rx)
        .await
        .expect("pending frame attempted")
        .expect("pending send signal");

    service
        .extended_store
        .actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            gen_rand_fiber_public_key(),
            vec![BroadcastMessage::NodeAnnouncement(late.clone())],
        ))
        .expect("queue late announcement");
    tokio::time::timeout(Duration::from_secs(3), async {
        while store.get_latest_node_announcement(&late.node_id).is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("late announcement saved");
    release_tx.send(()).expect("release pending frame");

    tokio::time::timeout(Duration::from_secs(3), async {
        while accepted.lock().expect("accepted frames lock").len() < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rebuilt frame accepted");
    let delivered = accepted.lock().expect("accepted frames lock");
    let node_ids = delivered
        .iter()
        .map(|message| match message {
            GossipMessage::BroadcastMessagesFilterResult(result) => {
                assert_eq!(result.messages.len(), 1);
                match &result.messages[0] {
                    BroadcastMessage::NodeAnnouncement(node) => node.node_id,
                    other => std::panic!("unexpected broadcast message: {other:?}"),
                }
            }
            other => std::panic!("unexpected gossip message: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        node_ids,
        [already_accepted, pending, late, later_pending].map(|node| node.node_id)
    );
    filter.stop(None);
}

#[async_trait::async_trait]
impl Actor for MockPassiveSender {
    type Msg = GossipActorMessage;
    type State = MockPassiveSenderState;
    type Arguments = Arc<StdMutex<Vec<GossipMessage>>>;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        accepted: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(MockPassiveSenderState {
            accepted,
            retried_third_frame: false,
        })
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::SendPassiveGossipMessage(frame, reply) = message {
            let mut accepted = state.accepted.lock().expect("accepted frames lock");
            let outcome = if accepted.len() == 2 && !state.retried_third_frame {
                state.retried_third_frame = true;
                PassiveSendOutcome::Retry
            } else {
                accepted.push(frame.message);
                PassiveSendOutcome::Accepted
            };
            let _ = reply.send(outcome);
        }
        Ok(())
    }
}

#[tokio::test]
async fn test_peer_filter_retries_third_frame_without_losing_store_history() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (service, _) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor,
        MockCkbChainClient::new(chain_state),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let now = crate::now_timestamp_as_millis_u64();
    let announcements = (0..3)
        .map(|offset| signed_node_announcement(2_000, now + offset))
        .collect::<Vec<_>>();
    for announcement in &announcements {
        store.save_node_announcement(announcement.clone());
    }
    let accepted = Arc::new(StdMutex::new(Vec::new()));
    let (sender, _) = Actor::spawn(None, MockPassiveSender, accepted.clone())
        .await
        .expect("start passive sender");
    let (filter, _) = Actor::spawn(
        None,
        PeerFilterActor {
            store: service.extended_store.clone(),
            peer: gen_rand_fiber_public_key(),
            gossip_actor: sender,
            frame_limit: 3_000,
        },
        Cursor::default(),
    )
    .await
    .expect("start peer filter");

    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if accepted.lock().expect("accepted frames lock").len() == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("all three frames must be delivered after the retry");
    let delivered = accepted.lock().expect("accepted frames lock");
    let node_ids = delivered
        .iter()
        .map(|frame| match frame {
            GossipMessage::BroadcastMessagesFilterResult(result) => {
                assert_eq!(result.messages.len(), 1);
                match &result.messages[0] {
                    BroadcastMessage::NodeAnnouncement(node) => node.node_id,
                    other => std::panic!("unexpected broadcast message: {other:?}"),
                }
            }
            other => std::panic!("unexpected gossip message: {other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        node_ids,
        announcements
            .iter()
            .map(|node| node.node_id)
            .collect::<Vec<_>>()
    );
    filter.stop(None);
}

#[test]
fn test_oversized_node_announcement_is_rejected() {
    let (store, _dir) = crate::test_utils::generate_store();
    let announcement = signed_node_announcement(70_000, crate::now_timestamp_as_millis_u64());
    assert!(announcement.verify(), "the signature itself is valid");
    assert!(announcement
        .addresses
        .iter()
        .any(crate::utils::is_addr_reachable));
    let single_frame =
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(vec![
            BroadcastMessage::NodeAnnouncement(announcement.clone()),
        ]));
    assert!(
        single_frame.to_molecule_bytes().len() < MAX_SERVICE_PROTOCOAL_DATA_SIZE,
        "the malicious announcement fits in one inbound frame"
    );
    assert!(verify_node_announcement(&announcement, &store).is_err());
}

#[tokio::test]
async fn test_oversized_node_announcement_is_rejected_before_pending_queue() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let chain_client = MockCkbChainClient::new(chain_state);
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        chain_client.clone(),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        chain_client,
    );
    let announcement = signed_node_announcement(70_000, crate::now_timestamp_as_millis_u64());
    let peer = gen_rand_fiber_public_key();

    let result = state
        .insert_message_to_be_saved_list(
            &peer,
            &BroadcastMessage::NodeAnnouncement(announcement.clone()),
        )
        .await;
    assert!(matches!(
        &result,
        Err(GossipMessageProcessingError::OversizedNodeAnnouncement(_))
    ));
    assert!(result
        .expect_err("oversized announcement")
        .violation()
        .is_none());
    assert!(state.messages_to_be_saved.is_empty());
    let cursor = announcement.cursor();
    assert!(matches!(
        state
            .save_active_sync_messages(
                &peer,
                vec![BroadcastMessage::NodeAnnouncement(announcement.clone())],
            )
            .await,
        ActiveSyncSaveMessagesResult::Validated(validated) if validated == cursor
    ));
    let mut invalid_signature = announcement;
    invalid_signature.signature =
        signed_node_announcement(70_000, invalid_signature.timestamp).signature;
    assert!(invalid_signature.signature.is_some());
    assert!(!invalid_signature.verify());
    assert!(matches!(
        state
            .save_active_sync_messages(
                &peer,
                vec![BroadcastMessage::NodeAnnouncement(invalid_signature)]
            )
            .await,
        ActiveSyncSaveMessagesResult::Rejected(GossipViolation::InvalidBroadcastMessage)
    ));

    let future = signed_node_announcement(70_000, crate::now_timestamp_as_millis_u64() + 120_000);
    assert!(future.verify());
    assert!(matches!(
        state
            .save_active_sync_messages(&peer, vec![BroadcastMessage::NodeAnnouncement(future)])
            .await,
        ActiveSyncSaveMessagesResult::Rejected(GossipViolation::PolicyRejectedMessage)
    ));
}

#[test]
fn test_filter_result_with_many_valid_announcements_fits_gossip_frame() {
    let (store, _dir) = crate::test_utils::generate_store();
    let messages = (0..100)
        .map(|offset| {
            let announcement =
                signed_node_announcement(2_000, crate::now_timestamp_as_millis_u64() + offset);
            assert!(verify_node_announcement(&announcement, &store).is_ok());
            BroadcastMessageWithTimestamp::NodeAnnouncement(announcement)
        })
        .collect();
    let updates = GossipMessageUpdates::new(messages);
    let policy = GossipPolicyState::default();
    let limit = outbound_batch_frame_limit(&policy);
    let results = updates.create_broadcast_messages_filter_results(limit);
    assert!(results.len() > 1);
    assert_eq!(
        results
            .iter()
            .map(|result| result.messages.len())
            .sum::<usize>(),
        100
    );
    for result in results {
        let message = GossipMessage::BroadcastMessagesFilterResult(result);
        assert!(message.clone().to_molecule_bytes().len() <= limit);
    }

    // The public batching API must enforce the protocol limit even if its
    // caller supplies an arbitrarily large budget.
    let results = updates.create_broadcast_messages_filter_results(usize::MAX);
    assert!(results.len() > 1);
    assert_eq!(
        results
            .iter()
            .map(|result| result.messages.len())
            .sum::<usize>(),
        100
    );
    for result in results {
        let message = GossipMessage::BroadcastMessagesFilterResult(result);
        assert!(message.to_molecule_bytes().len() <= MAX_SERVICE_PROTOCOAL_DATA_SIZE);
    }
}

#[test]
fn test_first_passive_frame_counts_envelope_at_two_message_boundary() {
    let (store, _dir) = crate::test_utils::generate_store();
    let now = crate::now_timestamp_as_millis_u64();
    let announcements = [
        signed_node_announcement(2_000, now),
        signed_node_announcement(2_000, now + 1),
    ];
    for announcement in &announcements {
        assert!(verify_node_announcement(announcement, &store).is_ok());
    }
    let messages = announcements
        .into_iter()
        .map(BroadcastMessageWithTimestamp::NodeAnnouncement)
        .collect::<Vec<_>>();
    let two_message_frame = GossipMessage::BroadcastMessagesFilterResult(
        BroadcastMessagesFilterResult::new(messages.iter().cloned().map(Into::into).collect()),
    );
    let frame_limit = two_message_frame.to_molecule_bytes().len() - 1;

    // An off-by-one boundary exposes a packer that counts messages but omits
    // the BroadcastMessagesFilterResult envelope.
    let (first, first_cursor) = first_passive_frame(&messages, frame_limit);
    let first = first.expect("first frame");
    assert_eq!(first_cursor, Some(messages[0].cursor()));
    assert!(matches!(
        &first,
        GossipMessage::BroadcastMessagesFilterResult(result) if result.messages.len() == 1
    ));
    assert!(first.to_molecule_bytes().len() <= frame_limit);

    let (second, second_cursor) = first_passive_frame(&messages[1..], frame_limit);
    let second = second.expect("second frame");
    assert_eq!(second_cursor, Some(messages[1].cursor()));
    assert!(first_cursor < second_cursor);
    assert!(matches!(
        &second,
        GossipMessage::BroadcastMessagesFilterResult(result) if result.messages.len() == 1
    ));
    assert!(second.to_molecule_bytes().len() <= frame_limit);
}

#[test]
fn test_filter_packing_respects_custom_burst_but_keeps_single_message() {
    let now = crate::now_timestamp_as_millis_u64();
    let updates = GossipMessageUpdates::new(
        (0..3)
            .map(|offset| {
                BroadcastMessageWithTimestamp::NodeAnnouncement(signed_node_announcement(
                    2_000,
                    now + offset,
                ))
            })
            .collect(),
    );
    let policy = outbound_policy(3_000, 3_000);
    let results =
        updates.create_broadcast_messages_filter_results(outbound_batch_frame_limit(&policy));
    assert_eq!(results.len(), 3);
    assert!(results.iter().all(|result| result.messages.len() == 1));
    assert!(results.into_iter().all(|result| {
        GossipMessage::BroadcastMessagesFilterResult(result)
            .to_molecule_bytes()
            .len()
            <= MAX_SERVICE_PROTOCOAL_DATA_SIZE
    }));

    let large_singleton = signed_node_announcement(3_500, now + 3);
    let singleton_frame =
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(vec![
            BroadcastMessage::NodeAnnouncement(large_singleton.clone()),
        ]));
    assert!(singleton_frame.to_molecule_bytes().len() > 3_000);
    assert!(node_announcement_encoded_len(&large_singleton) <= MAX_NODE_ANNOUNCEMENT_BYTES);
    let results = GossipMessageUpdates::new(vec![BroadcastMessageWithTimestamp::NodeAnnouncement(
        large_singleton,
    )])
    .create_broadcast_messages_filter_results(outbound_batch_frame_limit(&policy));
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].messages.len(), 1);
}

#[test]
fn test_get_result_with_many_valid_announcements_fits_gossip_frame() {
    let (store, _dir) = crate::test_utils::generate_store();
    let now = crate::now_timestamp_as_millis_u64();
    for offset in 0..100 {
        store.save_node_announcement(signed_node_announcement(2_000, now + offset));
    }
    let mut cursor = Cursor::default();
    let mut received = 0;
    let mut policy = GossipPolicyState::default();
    let limit = outbound_batch_frame_limit(&policy);
    let peer = gen_rand_fiber_public_key();
    let mut delayed = DelayedGossipMessageQueue::new(16);
    loop {
        let result = bounded_get_broadcast_messages_result(1, &store, &cursor, 100, limit);
        if result.messages.is_empty() {
            break;
        }
        let message = GossipMessage::GetBroadcastMessagesResult(result.clone());
        assert!(message.clone().to_molecule_bytes().len() <= limit);
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, message, 0)
            .expect("consecutive active-sync pages must not be dropped");
        received += result.messages.len();
        cursor = result.messages.last().unwrap().cursor().unwrap();
    }
    assert_eq!(received, 100);
}

#[test]
fn test_get_packing_stops_after_first_frame() {
    let announcement = signed_node_announcement(2_000, crate::now_timestamp_as_millis_u64());
    let visited = std::cell::Cell::new(0);
    let messages = (0..100).map(|_| {
        visited.set(visited.get() + 1);
        BroadcastMessage::NodeAnnouncement(announcement.clone())
    });
    let empty_size = GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
        id: 1,
        messages: Vec::new(),
    })
    .to_molecule_bytes()
    .len();
    let batches = split_broadcast_messages_by_frame(
        messages,
        empty_size,
        outbound_batch_frame_limit(&GossipPolicyState::default()),
        1,
    );
    assert_eq!(batches.len(), 1);
    assert!(
        visited.get() < 100,
        "later store records must not be encoded"
    );
}

#[test]
fn test_filter_does_not_relay_oversized_announcements_from_old_store() {
    let now = crate::now_timestamp_as_millis_u64();
    let honest = signed_node_announcement(0, now + 2);
    let updates = GossipMessageUpdates::new(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(signed_node_announcement(70_000, now)),
        BroadcastMessageWithTimestamp::NodeAnnouncement(signed_node_announcement(70_000, now + 1)),
        BroadcastMessageWithTimestamp::NodeAnnouncement(honest.clone()),
    ]);
    let results = updates.create_broadcast_messages_filter_results(outbound_batch_frame_limit(
        &GossipPolicyState::default(),
    ));
    let messages: Vec<_> = results
        .into_iter()
        .flat_map(|result| result.messages)
        .collect();
    assert_eq!(messages, vec![BroadcastMessage::NodeAnnouncement(honest)]);
}

#[tokio::test]
async fn test_query_result_with_repeated_valid_announcement_fits_gossip_frame() {
    let (store, _dir) = crate::test_utils::generate_store();
    let channel_context = ChannelTestContext::gen().await;
    let now = crate::now_timestamp_as_millis_u64();
    let announcement = signed_node_announcement_for_key(&channel_context.node1_sk, 2_000, now);
    let channel_announcement = channel_context.channel_announcement;
    let channel_outpoint = channel_announcement.channel_outpoint.clone();
    store.save_channel_announcement(now, channel_announcement);
    store.save_node_announcement(announcement);

    let queries = vec![
        BroadcastMessageQuery {
            channel_outpoint,
            flags: BroadcastMessageQueryFlags::NodeAnnouncementNode1,
        };
        100
    ];
    let mut policy = GossipPolicyState::default();
    let limit = outbound_batch_frame_limit(&policy);
    let result = bounded_query_broadcast_messages_result(1, &store, queries, limit);
    let message = GossipMessage::QueryBroadcastMessagesResult(result.clone());
    assert!(message.clone().to_molecule_bytes().len() <= limit);
    let peer = gen_rand_fiber_public_key();
    let mut delayed = DelayedGossipMessageQueue::new(16);
    for _ in 0..2 {
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, message.clone(), 0)
            .expect("consecutive query replies must not be dropped");
    }
    assert!(!result.missing_queries.is_empty());
    assert_eq!(result.messages.len() + result.missing_queries.len(), 100);
    assert!(result
        .missing_queries
        .iter()
        .all(|index| usize::from(*index) >= result.messages.len()));
}

#[tokio::test]
async fn test_query_result_skips_oversized_stored_announcement() {
    let (store, _dir) = crate::test_utils::generate_store();
    let channel_context = ChannelTestContext::gen().await;
    let now = crate::now_timestamp_as_millis_u64();
    let announcement = signed_node_announcement_for_key(&channel_context.node1_sk, 70_000, now);
    let channel_announcement = channel_context.channel_announcement;
    let channel_outpoint = channel_announcement.channel_outpoint.clone();
    store.save_channel_announcement(now, channel_announcement.clone());
    store.save_node_announcement(announcement);

    let result = bounded_query_broadcast_messages_result(
        1,
        &store,
        vec![
            BroadcastMessageQuery {
                channel_outpoint: channel_outpoint.clone(),
                flags: BroadcastMessageQueryFlags::NodeAnnouncementNode1,
            },
            BroadcastMessageQuery {
                channel_outpoint,
                flags: BroadcastMessageQueryFlags::ChannelAnnouncement,
            },
        ],
        outbound_batch_frame_limit(&GossipPolicyState::default()),
    );
    assert_eq!(result.missing_queries, vec![0]);
    assert_eq!(
        result.messages,
        vec![BroadcastMessage::ChannelAnnouncement(channel_announcement)]
    );
}

#[tokio::test]
async fn test_get_skips_record_that_fits_passive_but_not_get_envelope() {
    let (store, _dir) = crate::test_utils::generate_store();
    let context = ChannelTestContext::gen().await;
    let mut announcement = context.channel_announcement.clone();
    let make_script = |len| {
        ckb_types::packed::Script::new_builder()
            .args(ckb_types::bytes::Bytes::from(vec![0; len]).pack())
            .build()
    };
    let fits_passive = |announcement: &ChannelAnnouncement| {
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(vec![
            BroadcastMessage::ChannelAnnouncement(announcement.clone()),
        ]))
        .to_molecule_bytes()
        .len()
            <= MAX_SERVICE_PROTOCOAL_DATA_SIZE
    };
    let mut lower = 0;
    let mut upper = MAX_SERVICE_PROTOCOAL_DATA_SIZE;
    while lower < upper {
        let middle = (lower + upper).div_ceil(2);
        announcement.udt_type_script = Some(make_script(middle));
        if fits_passive(&announcement) {
            lower = middle;
        } else {
            upper = middle - 1;
        }
    }
    announcement.udt_type_script = Some(make_script(lower));
    assert!(fits_passive(&announcement));
    let get_size = GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
        id: 1,
        messages: vec![BroadcastMessage::ChannelAnnouncement(announcement.clone())],
    })
    .to_molecule_bytes()
    .len();
    assert!(get_size > MAX_SERVICE_PROTOCOAL_DATA_SIZE);
    let signed = announcement.message_to_sign();
    announcement.ckb_signature = Some(context.funding_tx_sk.sign_schnorr(signed));
    announcement.node1_signature = Some(context.node1_sk.sign(signed));
    announcement.node2_signature = Some(context.node2_sk.sign(signed));
    let now = crate::now_timestamp_as_millis_u64();
    store.save_channel_announcement(now, announcement);
    let next = signed_node_announcement(0, now + 1);
    store.save_node_announcement(next.clone());

    let result = bounded_get_broadcast_messages_result(
        1,
        &store,
        &Cursor::default(),
        1,
        MAX_SERVICE_PROTOCOAL_DATA_SIZE,
    );
    assert_eq!(
        result.messages,
        vec![BroadcastMessage::NodeAnnouncement(next)]
    );
}

// Test contracts map Secp256k1Lock to always-success, allowing unusually long
// type-script args. The mock chain does not execute scripts; this fixture proves
// the announcement and funding output agree under gossip's on-chain checks,
// rather than claiming validity on a production CKB chain.
fn set_funded_udt_channel_args(context: &mut ChannelTestContext, args_len: usize) {
    let udt_script = crate::ckb::contracts::get_script_by_contract(
        crate::ckb::contracts::Contract::Secp256k1Lock,
        &vec![0; args_len],
    );
    let amount = 100u128;
    let output = context
        .funding_tx
        .output(0)
        .expect("funding output")
        .as_builder()
        .capacity(20_000_000_000_000u64)
        .type_(Some(udt_script.clone()).pack())
        .build();
    context.funding_tx = context
        .funding_tx
        .as_advanced_builder()
        .set_outputs(vec![output])
        .set_outputs_data(vec![amount.to_le_bytes().to_vec().pack()])
        .build();
    let outpoint = context
        .funding_tx
        .output_pts_iter()
        .next()
        .expect("outpoint");
    let mut announcement = ChannelAnnouncement::new_unsigned(
        &context.node1_sk.pubkey(),
        &context.node2_sk.pubkey(),
        outpoint,
        get_chain_hash(),
        &context.funding_tx_sk.x_only_pub_key(),
        amount,
        Some(udt_script),
    );
    let hash = announcement.message_to_sign();
    announcement.ckb_signature = Some(context.funding_tx_sk.sign_schnorr(hash));
    announcement.node1_signature = Some(context.node1_sk.sign(hash));
    announcement.node2_signature = Some(context.node2_sk.sign(hash));
    context.channel_announcement = announcement;
}

async fn funded_udt_channel_with_args(args_len: usize) -> ChannelTestContext {
    let mut context = ChannelTestContext::gen().await;
    set_funded_udt_channel_args(&mut context, args_len);
    context
}

#[tokio::test]
async fn test_local_oversized_channel_announcement_does_not_publish_orphan_update() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor,
        MockCkbChainClient::new(chain_state),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;

    // A ready public channel publishes its announcement and initial update in
    // one batch. Rejecting only the oversized announcement would leave an
    // update that no fresh peer can resolve.
    let context = funded_udt_channel_with_args(131_000).await;
    let announcement = context.channel_announcement.clone();
    assert!(channel_announcement_encoded_len(&announcement) > MAX_CHANNEL_ANNOUNCEMENT_BYTES);
    let update = context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    );
    let marker = signed_node_announcement(0, now_timestamp_as_millis_u64());
    gossip_handle
        .actor()
        .send_message(GossipActorMessage::TryBroadcastMessages(vec![
            BroadcastMessageWithTimestamp::ChannelAnnouncement(1_000, announcement.clone()),
            BroadcastMessageWithTimestamp::ChannelUpdate(update.clone()),
            BroadcastMessageWithTimestamp::NodeAnnouncement(marker.clone()),
        ]))
        .expect("send local publication batch");

    // Waiting for a separately accepted record proves both actor mailboxes
    // processed the batch before we inspect the rejected channel records.
    tokio::time::timeout(Duration::from_secs(3), async {
        while store
            .get_latest_node_announcement(&marker.node_id)
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("marker publication completed");
    assert!(store
        .get_latest_channel_announcement(&announcement.channel_outpoint)
        .is_none());
    assert!(store
        .get_latest_channel_update(&update.channel_outpoint, true)
        .is_none());

    let page = bounded_get_broadcast_messages_result(
        1,
        &store,
        &Cursor::default(),
        MAX_NUM_OF_BROADCAST_MESSAGES as usize,
        MAX_SERVICE_PROTOCOAL_DATA_SIZE,
    );
    assert_eq!(page.messages.len(), 1);
    assert!(matches!(
        page.messages.first(),
        Some(BroadcastMessage::NodeAnnouncement(node)) if node.node_id == marker.node_id
    ));
}

#[tokio::test]
async fn test_funded_udt_announcement_unqueryable_as_singleton_is_rejected() {
    let (store, _dir) = crate::test_utils::generate_store();
    // A 132 KiB type-script argument fits a passive frame but not either reply
    // envelope. Use the actual encoded frames instead of assuming their overhead.
    let mut context = funded_udt_channel_with_args(132_600).await;
    while GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
        id: 1,
        messages: vec![BroadcastMessage::ChannelAnnouncement(
            context.channel_announcement.clone(),
        )],
        missing_queries: Vec::new(),
    })
    .to_molecule_bytes()
    .len()
        <= MAX_SERVICE_PROTOCOAL_DATA_SIZE
    {
        let len = context
            .channel_announcement
            .udt_type_script
            .as_ref()
            .expect("UDT script")
            .args()
            .raw_data()
            .len();
        set_funded_udt_channel_args(&mut context, len + 1);
    }
    let announcement = context.channel_announcement.clone();
    let passive_size =
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(vec![
            BroadcastMessage::ChannelAnnouncement(announcement.clone()),
        ]))
        .to_molecule_bytes()
        .len();
    assert!(passive_size <= MAX_SERVICE_PROTOCOAL_DATA_SIZE);
    let on_chain_info = ChannelOnchainInfo {
        timestamp: 1,
        first_output: context.funding_tx.output(0).expect("funding output").into(),
        first_output_data: context.funding_tx.outputs_data().get(0).expect("UDT data"),
        is_live: true,
    };
    assert!(
        matches!(
            verify_channel_announcement(&announcement, &on_chain_info, &store).await,
            Ok(false)
        ),
        "this is a signed announcement for a matching live UDT output"
    );

    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let peer = gen_rand_fiber_public_key();
    let (peer_actor, _) = Actor::spawn(
        None,
        MockDependencyQueryPeer,
        (Arc::new(StdMutex::new(Vec::new())), false),
    )
    .await
    .expect("start mock peer");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        peer_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    assert!(
        state
            .insert_message_to_be_saved_list(
                &peer,
                &BroadcastMessage::ChannelAnnouncement(announcement)
            )
            .await
            .is_err(),
        "an announcement that no peer can query must not enter gossip"
    );
}

#[tokio::test]
async fn test_funded_udt_announcement_unqueryable_in_full_batch_is_rejected() {
    let (store, _dir) = crate::test_utils::generate_store();
    let context = funded_udt_channel_with_args(131_000).await;
    let announcement = context.channel_announcement;
    let singleton_size =
        GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
            id: 1,
            messages: vec![BroadcastMessage::ChannelAnnouncement(announcement.clone())],
            missing_queries: Vec::new(),
        })
        .to_molecule_bytes()
        .len();
    let full_batch_size =
        GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
            id: 1,
            messages: vec![BroadcastMessage::ChannelAnnouncement(announcement.clone())],
            missing_queries: (1..MAX_NUM_OF_BROADCAST_MESSAGES).collect(),
        })
        .to_molecule_bytes()
        .len();
    assert!(singleton_size <= MAX_SERVICE_PROTOCOAL_DATA_SIZE);
    assert!(full_batch_size > MAX_SERVICE_PROTOCOAL_DATA_SIZE);

    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let peer = gen_rand_fiber_public_key();
    let (peer_actor, _) = Actor::spawn(
        None,
        MockDependencyQueryPeer,
        (Arc::new(StdMutex::new(Vec::new())), false),
    )
    .await
    .expect("start mock peer");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        peer_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    assert!(
        state
            .insert_message_to_be_saved_list(
                &peer,
                &BroadcastMessage::ChannelAnnouncement(announcement),
            )
            .await
            .is_err(),
        "an announcement must fit a reply with the other queries missing"
    );
}

#[tokio::test]
async fn test_active_sync_rejects_old_peer_unqueryable_channel_before_update() {
    let (store, _dir) = crate::test_utils::generate_store();
    let context = funded_udt_channel_with_args(131_000).await;
    let update = context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    );
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let (peer_actor, _) = Actor::spawn(
        None,
        MockDependencyQueryPeer,
        (Arc::new(StdMutex::new(Vec::new())), false),
    )
    .await
    .expect("start mock peer");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store.clone(),
        peer_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    // Simulate the CU having arrived on an earlier page: aborting the active
    // sync must not leave this update retrying after its CA is rejected.
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(
                &peer,
                &BroadcastMessage::ChannelUpdate(update.clone())
            )
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    let other_peer = gen_rand_fiber_public_key();
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(
                &other_peer,
                &BroadcastMessage::ChannelUpdate(update.clone()),
            )
            .await,
        Ok(InsertMessageStatus::InsertedDuplicate)
    ));
    assert!(state.messages_to_be_saved.contains_key(&peer));
    let result = state
        .save_active_sync_messages(
            &peer,
            vec![
                BroadcastMessage::ChannelAnnouncement(context.channel_announcement),
                BroadcastMessage::ChannelUpdate(update.clone()),
            ],
        )
        .await;
    assert!(matches!(
        result,
        ActiveSyncSaveMessagesResult::Rejected(GossipViolation::PolicyRejectedMessage)
    ));
    assert!(!state.messages_to_be_saved.contains_key(&peer));
    assert!(state.messages_to_be_saved.get(&other_peer).is_some_and(
        |messages| messages.contains(&BroadcastMessage::ChannelUpdate(update.clone()))
    ));
    assert!(store
        .get_latest_channel_update(&update.channel_outpoint, true)
        .is_none());
}

#[test]
fn test_outbound_gossip_frame_limit_rejects_oversized_result() {
    let announcement = signed_node_announcement(2_000, crate::now_timestamp_as_millis_u64());
    let result = GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
        id: 1,
        messages: vec![BroadcastMessage::NodeAnnouncement(announcement); 100],
        missing_queries: Vec::new(),
    });
    assert!(encode_gossip_message_for_frame(result).is_err());
}

#[test]
fn test_broadcast_result_len_validation_enforces_request_and_protocol_limit() {
    assert!(is_valid_broadcast_message_result_len(100, 100));
    assert!(!is_valid_broadcast_message_result_len(101, 100));
    assert!(!is_valid_broadcast_message_result_len(
        MAX_NUM_OF_BROADCAST_MESSAGES as usize + 1,
        MAX_NUM_OF_BROADCAST_MESSAGES as usize + 1
    ));
}

#[test]
fn test_query_result_validation_enforces_query_count_and_missing_indexes() {
    assert!(is_valid_query_broadcast_messages_result(
        &QueryBroadcastMessagesResult {
            id: 0,
            messages: vec![],
            missing_queries: vec![0, 1],
        },
        2,
    ));
    assert!(!is_valid_query_broadcast_messages_result(
        &QueryBroadcastMessagesResult {
            id: 0,
            messages: vec![],
            missing_queries: vec![0, 1],
        },
        1,
    ));
    assert!(!is_valid_query_broadcast_messages_result(
        &QueryBroadcastMessagesResult {
            id: 0,
            messages: vec![],
            missing_queries: vec![2],
        },
        2,
    ));
}

#[tokio::test]
async fn test_dependency_filter_replays_only_messages_with_returned_dependencies() {
    let channel_context_1 = ChannelTestContext::gen().await;
    let channel_context_2 = ChannelTestContext::gen().await;
    let update_with_dependency =
        BroadcastMessage::ChannelUpdate(channel_context_1.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ));
    let update_without_dependency =
        BroadcastMessage::ChannelUpdate(channel_context_2.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ));

    let replayed = filter_messages_with_returned_dependencies(
        &[BroadcastMessage::ChannelAnnouncement(
            channel_context_1.channel_announcement.clone(),
        )],
        &[update_with_dependency.clone(), update_without_dependency],
    );

    assert_eq!(replayed, vec![update_with_dependency]);
}

#[tokio::test]
async fn test_partial_dependency_result_keeps_unresolved_channel_update() {
    let channel_context_1 = ChannelTestContext::gen().await;
    let channel_context_2 = ChannelTestContext::gen().await;
    let update_1 =
        BroadcastMessage::ChannelUpdate(channel_context_1.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ));
    let update_2 =
        BroadcastMessage::ChannelUpdate(channel_context_2.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ));
    let pending = [update_1.clone(), update_2.clone()];
    let unresolved = unresolved_dependency_messages(
        &[BroadcastMessage::ChannelAnnouncement(
            channel_context_1.channel_announcement,
        )],
        &pending,
    );
    assert_eq!(unresolved, vec![update_2.clone()]);
    assert!(unresolved_dependency_messages(
        &[BroadcastMessage::ChannelAnnouncement(
            channel_context_2.channel_announcement,
        )],
        &unresolved,
    )
    .is_empty());
}

#[tokio::test]
async fn test_exhausted_dependency_query_allows_channel_update_to_be_readmitted() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let chain_client = MockCkbChainClient::new(chain_state);
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        chain_client.clone(),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        chain_client,
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let update = BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    ));
    assert!(matches!(
        state.insert_message_to_be_saved_list(&peer, &update).await,
        Ok(InsertMessageStatus::Inserted)
    ));
    assert_eq!(state.pending_channel_update_count_for_peer(&peer), 1);
    state.dependency_query_retries.insert(
        (peer, update.clone()),
        DependencyQueryRetry {
            attempts: MAX_DEPENDENCY_QUERY_TASKS_PER_PEER,
            next_at_ms: u64::MAX,
        },
    );
    // A later update was not part of the completed query and must retain its
    // first opportunity to fetch the announcement.
    let later = BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node2(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_001),
    ));
    assert!(matches!(
        state.insert_message_to_be_saved_list(&peer, &later).await,
        Ok(InsertMessageStatus::Inserted)
    ));
    assert_eq!(
        state
            .dependency_query_retries
            .get(&(peer, update.clone()))
            .map(|retry| retry.attempts),
        Some(MAX_DEPENDENCY_QUERY_TASKS_PER_PEER)
    );

    assert_eq!(
        state.expire_unresolved_dependency_messages(&peer, std::slice::from_ref(&update)),
        1
    );
    assert_eq!(state.pending_channel_update_count_for_peer(&peer), 1);
    assert!(state
        .messages_to_be_saved
        .get(&peer)
        .is_some_and(|messages| messages.contains(&later)));
    assert!(!state
        .dependency_query_retries
        .contains_key(&(peer, update.clone())));
    assert!(matches!(
        state.insert_message_to_be_saved_list(&peer, &update).await,
        Ok(InsertMessageStatus::Inserted)
    ));
}

#[tokio::test]
async fn test_deferred_channel_updates_are_charged_when_dependency_arrives() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 1,
        },
        store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let updates = [1_000, 1_002].map(|timestamp| {
        BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(timestamp),
        ))
    });
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(&peer, &updates[0])
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    state.dependency_query_retries.insert(
        (peer, updates[0].clone()),
        DependencyQueryRetry {
            attempts: 1,
            next_at_ms: u64::MAX,
        },
    );
    store.save_channel_announcement(999, context.channel_announcement.clone());
    state.prune_messages_to_be_saved().await;
    assert!(store
        .get_latest_channel_update(context.channel_outpoint(), true)
        .is_some());
    assert!(state.dependency_query_retries.is_empty());
    assert_eq!(
        state.allow_inbound_remote_broadcast_message(
            &peer,
            &updates[1],
            now_timestamp_as_millis_u64(),
        ),
        ChannelUpdateLimitDecision::PeerRateLimited,
        "the deferred update must consume the same rate-limit bucket as a direct update"
    );
}

#[tokio::test]
async fn test_active_retry_charges_previously_deferred_channel_update() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 1,
        },
        store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let updates = [1_000, 1_002].map(|timestamp| {
        BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(timestamp),
        ))
    });
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(&peer, &updates[0])
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    store.save_channel_announcement(999, context.channel_announcement.clone());
    assert!(matches!(
        state
            .save_active_sync_messages(&peer, vec![updates[0].clone()])
            .await,
        ActiveSyncSaveMessagesResult::Validated(_)
    ));
    assert!(store
        .get_latest_channel_update(context.channel_outpoint(), true)
        .is_some());
    assert_eq!(
        state.allow_inbound_remote_broadcast_message(
            &peer,
            &updates[1],
            now_timestamp_as_millis_u64(),
        ),
        ChannelUpdateLimitDecision::PeerRateLimited,
    );
}

#[tokio::test]
async fn test_deferred_channel_update_charge_uses_arrival_order() {
    assert_deferred_channel_update_charge_uses_arrival_order(false).await;
}

#[tokio::test]
async fn test_deferred_channel_update_charge_preserves_order_with_equal_receipt_millis() {
    assert_deferred_channel_update_charge_uses_arrival_order(true).await;
}

async fn assert_deferred_channel_update_charge_uses_arrival_order(equal_receipt_millis: bool) {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig {
            interval_ms: 1_000,
            burst: 1,
        },
        store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let updates = [1_000, 1_002].map(|timestamp| {
        BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(timestamp),
        ))
    });
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(&peer, &updates[1])
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    if !equal_receipt_millis {
        tokio::time::sleep(Duration::from_millis(1_100)).await;
    }
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(&peer, &updates[0])
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    if equal_receipt_millis {
        // The wall clock may tick between the two inserts. Force the boundary
        // that used to sort by the signed update timestamp instead of arrival.
        let second_receipt_ms =
            state.uncharged_channel_updates[&(peer, updates[0].clone())].received_at_ms;
        state
            .uncharged_channel_updates
            .get_mut(&(peer, updates[1].clone()))
            .expect("first arrival is awaiting its announcement")
            .received_at_ms = second_receipt_ms;
    }
    store.save_channel_announcement(999, context.channel_announcement.clone());
    state.prune_messages_to_be_saved().await;
    let saved = store
        .get_latest_channel_update(context.channel_outpoint(), true)
        .expect("newer update saved after the missing announcement");
    let BroadcastMessage::ChannelUpdate(expected) = &updates[1] else {
        unreachable!("test update")
    };
    assert_eq!(&saved, expected);
}

#[tokio::test]
async fn test_local_announcement_charges_deferred_update_before_new_key() {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let config = ChannelUpdateRateLimitConfig {
        interval_ms: 60_000,
        burst: 1,
    };
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        config.clone(),
        store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    state.channel_update_limiter = ChannelUpdateLimiter::with_limits(config, 1, 1);

    let first_peer = gen_rand_fiber_public_key();
    let second_peer = gen_rand_fiber_public_key();
    let first_channel = ChannelTestContext::gen().await;
    let second_channel = ChannelTestContext::gen().await;
    let first_update =
        BroadcastMessage::ChannelUpdate(first_channel.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ));
    let second_update =
        BroadcastMessage::ChannelUpdate(second_channel.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_001),
        ));
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(&first_peer, &first_update)
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    assert!(state
        .uncharged_channel_updates
        .contains_key(&(first_peer, first_update.clone())));

    // Local publication makes the first update ready. A later node-only active
    // page must not be the event that determines its priority over a new key.
    let announcement = BroadcastMessageWithTimestamp::from((
        BroadcastMessage::ChannelAnnouncement(first_channel.channel_announcement.clone()),
        999,
    ));
    state.store_and_broadcast_messages(&[announcement]);
    let node = signed_node_announcement(0, now_timestamp_as_millis_u64());
    assert!(matches!(
        state
            .save_active_sync_messages(&second_peer, vec![BroadcastMessage::NodeAnnouncement(node)])
            .await,
        ActiveSyncSaveMessagesResult::Validated(_)
    ));

    store.save_channel_announcement(999, second_channel.channel_announcement);
    assert_eq!(
        state.allow_inbound_remote_broadcast_message(
            &second_peer,
            &second_update,
            now_timestamp_as_millis_u64(),
        ),
        ChannelUpdateLimitDecision::GlobalCapacityExceeded,
        "the older deferred update must reserve the last rate-limit key first"
    );
    assert!(!state
        .uncharged_channel_updates
        .contains_key(&(first_peer, first_update)));
}

#[tokio::test]
async fn test_retry_cleanup_reads_only_updates_with_retry_state() {
    let (store, _dir) = crate::test_utils::generate_store();
    let counted_store = CountingGossipStore::new(store.clone());
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store,
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        counted_store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let first = BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    ));
    let second = BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node2(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_001),
    ));
    state
        .messages_to_be_saved
        .insert(peer, HashSet::from([first.clone(), second]));
    state.dependency_query_retries.insert(
        (peer, first.clone()),
        DependencyQueryRetry {
            attempts: 1,
            next_at_ms: 0,
        },
    );

    state.retain_active_dependency_retries();
    assert!(state.dependency_query_retries.contains_key(&(peer, first)));
    assert_eq!(counted_store.take_channel_announcement_reads(), 1);

    state.dependency_query_retries.clear();
    state.retain_active_dependency_retries();
    assert_eq!(counted_store.take_channel_announcement_reads(), 0);
}

#[tokio::test]
async fn test_node_only_active_page_does_not_scan_deferred_channel_updates() {
    let (store, _dir) = crate::test_utils::generate_store();
    let counted_store = CountingGossipStore::new(store.clone());
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store,
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        counted_store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let update = BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    ));
    assert!(matches!(
        state.insert_message_to_be_saved_list(&peer, &update).await,
        Ok(InsertMessageStatus::Inserted)
    ));
    counted_store.take_channel_announcement_reads();

    let node = signed_node_announcement(0, now_timestamp_as_millis_u64());
    let result = state
        .save_active_sync_messages(&peer, vec![BroadcastMessage::NodeAnnouncement(node)])
        .await;
    assert!(matches!(result, ActiveSyncSaveMessagesResult::Validated(_)));
    assert!(state
        .messages_to_be_saved
        .get(&peer)
        .is_some_and(|messages| messages.contains(&update)));
    assert_eq!(counted_store.take_channel_announcement_reads(), 0);
}

#[tokio::test]
async fn test_channel_update_only_active_page_does_not_scan_other_deferred_updates() {
    let (store, _dir) = crate::test_utils::generate_store();
    let deferred_channel = ChannelTestContext::gen().await;
    let active_channel = ChannelTestContext::gen().await;
    assert_ne!(
        deferred_channel.channel_outpoint(),
        active_channel.channel_outpoint()
    );
    let counted_store = CountingGossipStore::tracking_channel(
        store.clone(),
        deferred_channel.channel_outpoint().clone(),
    );
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let root_actor = get_test_root_actor().await;
    let (_, gossip_handle) = GossipService::start(
        GossipConfig::default(),
        store.clone(),
        chain_actor.clone(),
        MockCkbChainClient::new(chain_state.clone()),
        None,
        PeerChannelIndex::default(),
        root_actor.get_cell(),
    )
    .await;
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        counted_store.clone(),
        gossip_handle.actor().clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let deferred_peer = gen_rand_fiber_public_key();
    let active_peer = gen_rand_fiber_public_key();
    let deferred_update =
        BroadcastMessage::ChannelUpdate(deferred_channel.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ));
    assert!(matches!(
        state
            .insert_message_to_be_saved_list(&deferred_peer, &deferred_update)
            .await,
        Ok(InsertMessageStatus::Inserted)
    ));
    store.save_channel_announcement(999, active_channel.channel_announcement.clone());
    let active_update =
        BroadcastMessage::ChannelUpdate(active_channel.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_001),
        ));
    counted_store.take_channel_announcement_reads();

    assert!(matches!(
        state
            .save_active_sync_messages(&active_peer, vec![active_update])
            .await,
        ActiveSyncSaveMessagesResult::Validated(_)
    ));
    assert_eq!(
        counted_store.take_channel_announcement_reads(),
        0,
        "a CU-only page must not look up unrelated deferred dependencies"
    );
    assert!(state
        .uncharged_channel_updates
        .contains_key(&(deferred_peer, deferred_update)));
}

#[tokio::test]
async fn test_older_deferred_update_is_charged_before_later_update() {
    for announcement_persisted in [false, true] {
        let (store, _dir) = crate::test_utils::generate_store();
        let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
        let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
            .await
            .expect("start mock chain actor")
            .0;
        let root_actor = get_test_root_actor().await;
        let (_, gossip_handle) = GossipService::start(
            GossipConfig::default(),
            store.clone(),
            chain_actor.clone(),
            MockCkbChainClient::new(chain_state.clone()),
            None,
            PeerChannelIndex::default(),
            root_actor.get_cell(),
        )
        .await;
        let mut state = ExtendedGossipMessageStoreState::new(
            false,
            ChannelUpdateRateLimitConfig {
                interval_ms: 1_000,
                burst: 1,
            },
            store.clone(),
            gossip_handle.actor().clone(),
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            MockCkbChainClient::new(chain_state),
        );
        let peer = gen_rand_fiber_public_key();
        let context = ChannelTestContext::gen().await;
        let updates = [1_000, 1_002].map(|timestamp| {
            BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
                ChannelUpdateChannelFlags::empty(),
                42,
                42,
                42,
                Some(timestamp),
            ))
        });
        assert!(matches!(
            state
                .insert_message_to_be_saved_list(&peer, &updates[0])
                .await,
            Ok(InsertMessageStatus::Inserted)
        ));
        let earlier = now_timestamp_as_millis_u64() - 2_000;
        state
            .uncharged_channel_updates
            .get_mut(&(peer, updates[0].clone()))
            .expect("first update is awaiting its announcement")
            .received_at_ms = earlier;

        if announcement_persisted {
            store.save_channel_announcement(999, context.channel_announcement.clone());
        } else {
            assert!(matches!(
                state
                    .insert_message_to_be_saved_list(
                        &peer,
                        &BroadcastMessage::ChannelAnnouncement(
                            context.channel_announcement.clone(),
                        ),
                    )
                    .await,
                Ok(InsertMessageStatus::Inserted)
            ));
        }

        assert_eq!(
            state.allow_inbound_remote_broadcast_message(
                &peer,
                &updates[1],
                now_timestamp_as_millis_u64(),
            ),
            ChannelUpdateLimitDecision::Allowed
        );
        assert!(matches!(
            state
                .insert_message_to_be_saved_list(&peer, &updates[1])
                .await,
            Ok(InsertMessageStatus::Inserted)
        ));
        if !announcement_persisted {
            store.save_channel_announcement(999, context.channel_announcement.clone());
        }
        state.charge_ready_deferred_channel_updates(None);
        let pending = state
            .messages_to_be_saved
            .get(&peer)
            .expect("updates remain pending for verification");
        assert!(
            pending.contains(&updates[0]),
            "the earlier valid update must not be rejected when announcement_persisted={announcement_persisted}"
        );
        assert!(pending.contains(&updates[1]));
    }
}

#[test]
fn test_incomplete_backlog_is_local_backpressure_not_peer_violation() {
    assert_eq!(
        GossipMessageProcessingError::IncompleteBacklogFull.violation(),
        None
    );
}

struct MockPartialDependencyPeer;

struct MockPartialDependencyPeerState {
    announcements: [ChannelAnnouncement; 2],
    query_count: Arc<AtomicU64>,
}

#[async_trait::async_trait]
impl Actor for MockPartialDependencyPeer {
    type Msg = GossipActorMessage;
    type State = MockPartialDependencyPeerState;
    type Arguments = ([ChannelAnnouncement; 2], Arc<AtomicU64>);

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        (announcements, query_count): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(MockPartialDependencyPeerState {
            announcements,
            query_count,
        })
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::QueryBroadcastMessages(_, queries, reply) = message {
            let index = state.query_count.fetch_add(1, Ordering::SeqCst) as usize;
            let announcement = state.announcements[index.min(1)].clone();
            let missing_queries = queries
                .iter()
                .enumerate()
                .filter_map(|(index, query)| {
                    (query.channel_outpoint != announcement.channel_outpoint)
                        .then_some(index as u16)
                })
                .collect();
            let _ = reply.send(Ok(QueryBroadcastMessagesResult {
                id: 0,
                messages: vec![BroadcastMessage::ChannelAnnouncement(announcement)],
                missing_queries,
            }));
        }
        Ok(())
    }
}

#[tokio::test]
async fn test_partial_dependency_reply_resolves_both_channel_updates() {
    let (store, _dir) = crate::test_utils::generate_store();
    let contexts = [
        ChannelTestContext::gen().await,
        ChannelTestContext::gen().await,
    ];
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    {
        let mut chain = chain_state.write().expect("chain state lock");
        for context in &contexts {
            chain.txs.insert(
                context.funding_tx.hash().into(),
                crate::ckb::GetTxResponse {
                    transaction: Some(context.funding_tx.clone()),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        1,
                        crate::fiber::types::Hash256::from([7u8; 32]).into(),
                        0,
                    ),
                },
            );
        }
    }
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let query_count = Arc::new(AtomicU64::new(0));
    let (peer_actor, _) = Actor::spawn(
        None,
        MockPartialDependencyPeer,
        (
            [
                contexts[0].channel_announcement.clone(),
                contexts[1].channel_announcement.clone(),
            ],
            query_count.clone(),
        ),
    )
    .await
    .expect("start mock dependency peer");
    let extended_store = ExtendedGossipMessageStore::new(
        Duration::from_millis(20),
        false,
        ChannelUpdateRateLimitConfig::default(),
        store.clone(),
        peer_actor.clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
        peer_actor.get_cell(),
    )
    .await;
    let peer = gen_rand_fiber_public_key();
    let updates = contexts
        .iter()
        .map(|context| {
            BroadcastMessage::ChannelUpdate(context.create_channel_update_of_node1(
                ChannelUpdateChannelFlags::empty(),
                42,
                42,
                42,
                Some(1_000),
            ))
        })
        .collect();
    extended_store
        .actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            peer, updates,
        ))
        .expect("store actor alive");

    // A partial reply must trigger the omitted singleton query in the same
    // task, not wait for the five-second task retry delay.
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if contexts.iter().all(|context| {
                store
                    .get_latest_channel_update(context.channel_outpoint(), true)
                    .is_some()
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both channel updates must be saved after partial replies");
    assert_eq!(query_count.load(Ordering::SeqCst), 2);
}

struct MockDependencyQueryPeer;

struct MockBoundedDependencyPeer;

#[async_trait::async_trait]
impl Actor for MockBoundedDependencyPeer {
    type Msg = GossipActorMessage;
    type State = (Store, Arc<StdMutex<Vec<Vec<BroadcastMessageQuery>>>>);
    type Arguments = Self::State;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(args)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        (store, queries_seen): &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::QueryBroadcastMessages(_, queries, reply) = message {
            queries_seen
                .lock()
                .expect("query log lock")
                .push(queries.clone());
            let result = bounded_query_broadcast_messages_result(
                0,
                store,
                queries,
                MAX_SERVICE_PROTOCOAL_DATA_SIZE,
            );
            let _ = reply.send(Ok(result));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Actor for MockDependencyQueryPeer {
    type Msg = GossipActorMessage;
    type State = (Arc<StdMutex<Vec<Vec<BroadcastMessageQuery>>>>, bool);
    type Arguments = Self::State;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(args)
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        (queries_seen, fail): &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::QueryBroadcastMessages(_, queries, reply) = message {
            queries_seen
                .lock()
                .expect("query log lock")
                .push(queries.clone());
            let result = if *fail {
                Err(GossipError::Timeout)
            } else {
                Ok(QueryBroadcastMessagesResult {
                    id: 0,
                    messages: Vec::new(),
                    missing_queries: (0..queries.len()).map(|index| index as u16).collect(),
                })
            };
            let _ = reply.send(result);
        }
        Ok(())
    }
}

struct MockDependencyQueryCompletion;

#[tokio::test]
async fn test_opposite_channel_updates_query_large_dependency_only_once() {
    let (local_store, _local_dir) = crate::test_utils::generate_store();
    let (remote_store, _remote_dir) = crate::test_utils::generate_store();
    let mut context = funded_udt_channel_with_args(130_500).await;
    let mut encoded_len = 0;
    for args_len in 130_500..130_750 {
        set_funded_udt_channel_args(&mut context, args_len);
        encoded_len = channel_announcement_encoded_len(&context.channel_announcement);
        if encoded_len == MAX_CHANNEL_ANNOUNCEMENT_BYTES {
            break;
        }
    }
    assert_eq!(encoded_len, MAX_CHANNEL_ANNOUNCEMENT_BYTES);
    let largest_query_reply =
        GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
            id: 0,
            messages: vec![BroadcastMessage::ChannelAnnouncement(
                context.channel_announcement.clone(),
            )],
            missing_queries: (1..MAX_NUM_OF_BROADCAST_MESSAGES).collect(),
        });
    assert_eq!(
        largest_query_reply.to_molecule_bytes().len(),
        MAX_SERVICE_PROTOCOAL_DATA_SIZE,
        "the shared CA limit must match the actual Molecule reply envelope"
    );
    let channel_outpoint = context.channel_outpoint().clone();
    remote_store.save_channel_announcement(1_000, context.channel_announcement.clone());
    let duplicate_queries = vec![
        BroadcastMessageQuery {
            channel_outpoint: channel_outpoint.clone(),
            flags: BroadcastMessageQueryFlags::ChannelAnnouncement,
        };
        2
    ];
    let two_query_result = bounded_query_broadcast_messages_result(
        0,
        &remote_store,
        duplicate_queries,
        MAX_SERVICE_PROTOCOAL_DATA_SIZE,
    );
    assert_eq!(two_query_result.messages.len(), 1);
    assert_eq!(two_query_result.missing_queries, vec![1]);
    let updates = [
        context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ),
        context.create_channel_update_of_node2(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(1_000),
        ),
    ];
    assert!(unresolved_dependency_messages(
        &two_query_result.messages,
        &updates
            .iter()
            .cloned()
            .map(BroadcastMessage::ChannelUpdate)
            .collect::<Vec<_>>(),
    )
    .is_empty());

    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let queries_seen = Arc::new(StdMutex::new(Vec::new()));
    let (peer_actor, _) = Actor::spawn(
        None,
        MockBoundedDependencyPeer,
        (remote_store, queries_seen.clone()),
    )
    .await
    .expect("start bounded dependency peer");
    let (reply, result) = tokio::sync::oneshot::channel();
    let (completion_actor, _) = Actor::spawn(None, MockDependencyQueryCompletion, reply)
        .await
        .expect("start query completion");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        local_store,
        peer_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    for update in updates {
        assert!(matches!(
            state
                .insert_message_to_be_saved_list(&peer, &BroadcastMessage::ChannelUpdate(update))
                .await,
            Ok(InsertMessageStatus::Inserted)
        ));
    }
    state.spawn_query_tasks(&completion_actor);
    let result = tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .expect("query task completed")
        .expect("query completion received");
    assert_eq!(result.attempted.len(), 2);
    let queries = queries_seen.lock().expect("query log lock");
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].len(),
        1,
        "one announcement resolves both updates"
    );
    assert_eq!(queries[0][0].channel_outpoint, channel_outpoint);
}

#[async_trait::async_trait]
impl Actor for MockDependencyQueryCompletion {
    type Msg = ExtendedGossipMessageStoreMessage;
    type State = Option<tokio::sync::oneshot::Sender<QueryResult>>;
    type Arguments = tokio::sync::oneshot::Sender<QueryResult>;

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        reply: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(Some(reply))
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        reply: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let ExtendedGossipMessageStoreMessage::QueryTaskDone(result) = message {
            let _ = reply.take().expect("one query completion").send(result);
        }
        Ok(())
    }
}

struct DependencyQueryTaskObservation {
    attempted_outpoints: HashSet<OutPoint>,
    queries: Vec<Vec<BroadcastMessageQuery>>,
    pending_outpoints: HashSet<OutPoint>,
    retry_attempts: HashMap<OutPoint, u8>,
}

async fn run_dependency_query_task(
    update_count: usize,
    fail: bool,
) -> DependencyQueryTaskObservation {
    let (store, _dir) = crate::test_utils::generate_store();
    let chain_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, chain_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let queries_seen = Arc::new(StdMutex::new(Vec::new()));
    let (query_actor, _) =
        Actor::spawn(None, MockDependencyQueryPeer, (queries_seen.clone(), fail))
            .await
            .expect("start mock query peer");
    let (reply, result) = tokio::sync::oneshot::channel();
    let (completion_actor, _) = Actor::spawn(None, MockDependencyQueryCompletion, reply)
        .await
        .expect("start mock query completion");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        query_actor.clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(chain_state),
    );
    let peer = gen_rand_fiber_public_key();
    let context = ChannelTestContext::gen().await;
    let base = context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    );
    for index in 0..update_count {
        let mut update = base.clone();
        update.channel_outpoint = update
            .channel_outpoint
            .as_builder()
            .index(index as u32)
            .build();
        let message = BroadcastMessage::ChannelUpdate(update);
        assert!(matches!(
            state.insert_message_to_be_saved_list(&peer, &message).await,
            Ok(InsertMessageStatus::Inserted)
        ));
        state.dependency_query_retries.insert(
            (peer, message),
            DependencyQueryRetry {
                attempts: MAX_DEPENDENCY_QUERY_TASKS_PER_PEER - 1,
                next_at_ms: 0,
            },
        );
    }
    state.spawn_query_tasks(&completion_actor);
    let result = tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .expect("query task completed")
        .expect("query completion received");
    let queries = queries_seen.lock().expect("query log lock").clone();
    let attempted_outpoints = result
        .attempted
        .iter()
        .map(|message| match message {
            BroadcastMessage::ChannelUpdate(update) => update.channel_outpoint.clone(),
            other => std::panic!("unexpected pending message: {other:?}"),
        })
        .collect();
    state.finish_dependency_query_task(result);
    let pending_outpoints = state
        .messages_to_be_saved
        .get(&peer)
        .into_iter()
        .flatten()
        .filter_map(|message| match message {
            BroadcastMessage::ChannelUpdate(update) => Some(update.channel_outpoint.clone()),
            _ => None,
        })
        .collect();
    let retry_attempts = state
        .dependency_query_retries
        .iter()
        .filter_map(|((retry_peer, message), retry)| {
            if *retry_peer != peer {
                return None;
            }
            match message {
                BroadcastMessage::ChannelUpdate(update) => {
                    Some((update.channel_outpoint.clone(), retry.attempts))
                }
                _ => None,
            }
        })
        .collect();
    completion_actor.stop(None);
    query_actor.stop(None);
    state.chain_actor.stop(None);
    DependencyQueryTaskObservation {
        attempted_outpoints,
        queries,
        pending_outpoints,
        retry_attempts,
    }
}

#[tokio::test]
async fn test_failed_dependency_chunk_does_not_attempt_unqueried_updates() {
    let observation = run_dependency_query_task(101, true).await;
    let queries = &observation.queries;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].len(), DEFAULT_NUM_OF_BROADCAST_MESSAGE as usize);
    let queried = queries[0]
        .iter()
        .map(|query| query.channel_outpoint.clone())
        .collect::<HashSet<_>>();
    assert_eq!(
        observation.pending_outpoints.len(),
        1,
        "the update omitted from the failed chunk must retain its retry budget"
    );
    let untouched = observation
        .pending_outpoints
        .iter()
        .next()
        .expect("unqueried update remains pending");
    assert!(!queried.contains(untouched));
    assert_eq!(observation.retry_attempts.len(), 1);
    assert_eq!(
        observation.retry_attempts.get(untouched),
        Some(&(MAX_DEPENDENCY_QUERY_TASKS_PER_PEER - 1)),
        "unqueried update must not consume its final retry"
    );
    assert_eq!(observation.attempted_outpoints, queried);
}

#[tokio::test]
async fn test_empty_dependency_reply_backs_off_without_subdividing() {
    let observation = run_dependency_query_task(2, false).await;
    let queries = observation.queries;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].len(), 2);
    assert_eq!(observation.attempted_outpoints.len(), 2);
}

#[test]
fn test_delayed_outbound_queue_rejects_peer_byte_budget_overflow() {
    let peer = gen_rand_fiber_public_key();
    let message = chargeable_response(0);
    let bytes = outbound_gossip_message_cost(&message).expect("chargeable response");
    assert!(bytes > 0);

    let mut policy = outbound_policy(bytes * 10, bytes);
    let mut delayed_messages = DelayedGossipMessageQueue::new(16);

    assert!(reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed_messages,
        &peer,
        message.clone(),
        0,
    )
    .expect("immediate send")
    .is_some());
    assert!(reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed_messages,
        &peer,
        message.clone(),
        0,
    )
    .expect("first delayed payload")
    .is_none());
    assert!(
        reserve_or_delay_outbound_message(&mut policy, &mut delayed_messages, &peer, message, 0,)
            .is_err(),
        "queued bytes for one peer must be capped, not only queued item count"
    );
}

#[test]
fn test_passive_backlog_does_not_occupy_solicited_reply_queue() {
    let announcement = signed_node_announcement(2_000, now_timestamp_as_millis_u64());
    let passive =
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult::new(vec![
            BroadcastMessage::NodeAnnouncement(announcement.clone()),
        ]));
    let replies = [
        GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
            id: 1,
            messages: vec![BroadcastMessage::NodeAnnouncement(announcement.clone())],
        }),
        GossipMessage::QueryBroadcastMessagesResult(QueryBroadcastMessagesResult {
            id: 2,
            messages: vec![BroadcastMessage::NodeAnnouncement(announcement)],
            missing_queries: Vec::new(),
        }),
    ];

    for reply in replies {
        let peer = gen_rand_fiber_public_key();
        let passive_bytes = outbound_gossip_message_cost(&passive).expect("passive frame cost");
        let reply_bytes = outbound_gossip_message_cost(&reply).expect("reply cost");
        let burst = passive_bytes.max(reply_bytes);
        assert!(burst < passive_bytes * 2);
        let mut policy = outbound_policy(burst * 10, burst);
        let mut delayed = DelayedGossipMessageQueue::new(16);
        assert!(reserve_or_delay_outbound_message(
            &mut policy,
            &mut delayed,
            &peer,
            passive.clone(),
            0,
        )
        .expect("first passive frame")
        .is_some());
        let retry_ms = policy.estimate_outbound_message_delay(&peer, passive_bytes, 0);
        let error =
            reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, passive.clone(), 0)
                .expect_err("rate-limited passive frames remain with the filter processor");
        assert!(error.to_string().contains(&format!("{retry_ms} ms")));
        assert!(delayed.messages.is_empty());
        assert!(reserve_or_delay_outbound_message(
            &mut policy,
            &mut delayed,
            &peer,
            reply.clone(),
            0
        )
        .expect("solicited reply must enter the queue")
        .is_none());
        assert_eq!(delayed.messages.len(), 1);
        let ready_at = delayed
            .next_ready_at_ms()
            .expect("queued reply has a deadline");
        let sent = delayed.drain_ready(ready_at);
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent.into_iter()
                .next()
                .expect("queued reply")
                .message
                .to_molecule_bytes(),
            reply.to_molecule_bytes()
        );
    }
}

#[test]
fn test_low_configured_rate_keeps_consecutive_get_pages_sendable() {
    let config = serde_json::from_str::<GossipPolicyConfig>(
        r#"{"outbound_peer":{"rate_bytes_per_sec":2000},"outbound_global":{"rate_bytes_per_sec":2000}}"#,
    )
    .expect("low configured rate is raised for sync replies");
    let mut policy = GossipPolicyState::new(config);
    let mut delayed = DelayedGossipMessageQueue::new(16);
    let peer = gen_rand_fiber_public_key();
    let now = now_timestamp_as_millis_u64();
    let messages = (0..40)
        .map(|offset| {
            BroadcastMessage::NodeAnnouncement(signed_node_announcement(2_700, now + offset))
        })
        .collect::<Vec<_>>();
    let page = |id| {
        GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
            id,
            messages: messages.clone(),
        })
    };
    let first = page(1);
    let bytes = outbound_gossip_message_cost(&first).expect("chargeable GET reply");
    assert!((100_000..=MAX_SERVICE_PROTOCOAL_DATA_SIZE as u64).contains(&bytes));
    assert!(
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, first, 0)
            .expect("first GET page")
            .is_some()
    );
    assert!(
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, page(2), 0)
            .expect("second GET page must not be dropped")
            .is_none()
    );
    assert!(delayed.next_ready_at_ms().expect("second page is queued") < 10_000);
}

#[test]
fn test_passive_frames_retry_when_rate_limit_refills() {
    let peer = gen_rand_fiber_public_key();
    let now = crate::now_timestamp_as_millis_u64();
    let updates = GossipMessageUpdates::new(
        (0..3)
            .map(|offset| {
                BroadcastMessageWithTimestamp::NodeAnnouncement(signed_node_announcement(
                    2_000,
                    now + offset,
                ))
            })
            .collect(),
    );
    let mut policy = outbound_policy(3_000, 3_000);
    let frames = updates
        .create_broadcast_messages_filter_results(outbound_batch_frame_limit(&policy))
        .into_iter()
        .map(GossipMessage::BroadcastMessagesFilterResult)
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 3);
    assert!(frames.iter().all(|frame| {
        let bytes = outbound_gossip_message_cost(frame).expect("passive frame");
        (2_000..3_000).contains(&bytes)
    }));
    let mut delayed = DelayedGossipMessageQueue::new(16);

    let first =
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, frames[0].clone(), 0)
            .expect("first frame sent immediately")
            .expect("first frame is not delayed");
    assert_eq!(
        first.to_molecule_bytes(),
        frames[0].clone().to_molecule_bytes()
    );
    assert!(matches!(
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, frames[1].clone(), 0),
        Err(OutboundAdmissionError::PassiveRateLimited(_))
    ));
    assert!(delayed.messages.is_empty());

    let second_bytes = outbound_gossip_message_cost(&frames[1]).expect("second frame cost");
    let second_ready = policy.estimate_outbound_message_delay(&peer, second_bytes, 0);
    let second_sent = reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed,
        &peer,
        frames[1].clone(),
        second_ready,
    )
    .expect("second frame retries after rate limit refills")
    .expect("second frame sent immediately");
    assert_eq!(
        second_sent.to_molecule_bytes(),
        frames[1].clone().to_molecule_bytes()
    );

    assert!(matches!(
        reserve_or_delay_outbound_message(
            &mut policy,
            &mut delayed,
            &peer,
            frames[2].clone(),
            second_ready,
        ),
        Err(OutboundAdmissionError::PassiveRateLimited(_))
    ));
    let third_bytes = outbound_gossip_message_cost(&frames[2]).expect("third frame cost");
    let third_ready =
        second_ready + policy.estimate_outbound_message_delay(&peer, third_bytes, second_ready);
    let third_sent = reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed,
        &peer,
        frames[2].clone(),
        third_ready,
    )
    .expect("third frame retries after rate limit refills")
    .expect("third frame sent immediately");
    assert_eq!(
        third_sent.to_molecule_bytes(),
        frames[2].clone().to_molecule_bytes()
    );
    assert!(delayed.messages.is_empty());
}

#[test]
fn test_delayed_outbound_queue_rejects_global_byte_budget_overflow() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let message = chargeable_response(0);
    let bytes = outbound_gossip_message_cost(&message).expect("chargeable response");
    assert!(bytes > 0);

    let mut policy = outbound_policy(bytes, bytes * 10);
    let mut delayed_messages = DelayedGossipMessageQueue::new(16);

    assert!(reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed_messages,
        &peer1,
        message.clone(),
        0,
    )
    .expect("immediate send")
    .is_some());
    assert!(reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed_messages,
        &peer1,
        message.clone(),
        0,
    )
    .expect("first delayed payload")
    .is_none());
    assert!(
        reserve_or_delay_outbound_message(&mut policy, &mut delayed_messages, &peer2, message, 0,)
            .is_err(),
        "queued bytes across peers must be globally capped"
    );
}

impl<S, C> GossipService<S, C>
where
    S: GossipMessageStore + Clone + Send + Sync + 'static,
    C: CkbChainClient + Clone + Send + Sync + 'static,
{
    pub(crate) fn get_extended_actor(&self) -> &ActorRef<ExtendedGossipMessageStoreMessage> {
        &self.extended_store.actor
    }
}
