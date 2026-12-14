use super::*;
use crate::{
    ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient},
    fiber::{
        gossip_policy::{ByteRateLimitConfig, GossipBanConfig},
        types::ChannelUpdateChannelFlags,
    },
    tests::{gen_utils::gen_rand_fiber_public_key, test_utils::get_test_root_actor},
    ChannelTestContext,
};
use ckb_types::prelude::{Builder, Pack};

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

struct HoldFirstPassiveSender;

struct HoldFirstPassiveSenderState {
    accepted: Arc<StdMutex<Vec<GossipMessage>>>,
    first_send: Option<tokio::sync::oneshot::Sender<()>>,
    release_first: Option<tokio::sync::oneshot::Receiver<()>>,
}

#[async_trait::async_trait]
impl Actor for HoldFirstPassiveSender {
    type Msg = GossipActorMessage;
    type State = HoldFirstPassiveSenderState;
    type Arguments = (
        Arc<StdMutex<Vec<GossipMessage>>>,
        tokio::sync::oneshot::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    );

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        (accepted, first_send, release_first): Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(HoldFirstPassiveSenderState {
            accepted,
            first_send: Some(first_send),
            release_first: Some(release_first),
        })
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::SendPassiveGossipMessage(frame, reply) = message {
            let outcome = if let Some(release_first) = state.release_first.take() {
                let _ = state.first_send.take().expect("first send signal").send(());
                let _ = release_first.await;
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
    let existing = signed_node_announcement(100, now - 1);
    let late = signed_node_announcement(100, now - 2);
    store.save_node_announcement(existing.clone());

    let accepted = Arc::new(StdMutex::new(Vec::new()));
    let (first_send_tx, first_send_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (sender, _) = Actor::spawn(
        None,
        HoldFirstPassiveSender,
        (accepted.clone(), first_send_tx, release_rx),
    )
    .await
    .expect("start passive sender");
    let (filter, _) = Actor::spawn(
        None,
        PeerFilterActor {
            store: service.extended_store.clone(),
            peer: gen_rand_fiber_public_key(),
            gossip_actor: sender,
            frame_limit: MAX_SERVICE_PROTOCOAL_DATA_SIZE,
        },
        Cursor::default(),
    )
    .await
    .expect("start peer filter");
    tokio::time::timeout(Duration::from_secs(3), first_send_rx)
        .await
        .expect("first frame attempted")
        .expect("first send signal");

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
    release_tx.send(()).expect("release first frame");

    tokio::time::timeout(Duration::from_secs(3), async {
        while accepted.lock().expect("accepted frames lock").is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rebuilt frame accepted");
    let delivered = accepted.lock().expect("accepted frames lock");
    let GossipMessage::BroadcastMessagesFilterResult(result) = &delivered[0] else {
        std::panic!("expected passive filter result");
    };
    assert_eq!(
        result.messages,
        vec![
            BroadcastMessage::NodeAnnouncement(late),
            BroadcastMessage::NodeAnnouncement(existing),
        ]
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
    let mut policy = GossipPolicyState::default();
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
    let peer = gen_rand_fiber_public_key();
    let mut delayed = DelayedGossipMessageQueue::new(16);
    for result in results {
        let message = GossipMessage::BroadcastMessagesFilterResult(result);
        assert!(message.clone().to_molecule_bytes().len() <= limit);
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, message, 0)
            .expect("consecutive passive batches must not be dropped");
    }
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

    tokio::time::timeout(Duration::from_secs(10), async {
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
    assert!(query_count.load(Ordering::SeqCst) >= 2);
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
fn test_passive_frames_can_retry_after_queue_capacity_returns() {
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
    assert!(reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed,
        &peer,
        frames[1].clone(),
        0
    )
    .expect("second frame queued")
    .is_none());
    assert!(reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed,
        &peer,
        frames[2].clone(),
        0
    )
    .is_err());

    let second_ready = delayed.next_ready_at_ms().expect("queued frame");
    let sent = delayed.drain_ready(second_ready);
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].message.clone().to_molecule_bytes(),
        frames[1].clone().to_molecule_bytes()
    );
    let third_decision = reserve_or_delay_outbound_message(
        &mut policy,
        &mut delayed,
        &peer,
        frames[2].clone(),
        second_ready,
    )
    .expect("third frame can be retried after the second leaves the queue");
    let third_sent = match third_decision {
        Some(message) => message,
        None => {
            let third_ready = delayed.next_ready_at_ms().expect("retried frame queued");
            let sent = delayed.drain_ready(third_ready);
            assert_eq!(sent.len(), 1);
            sent[0].message.clone()
        }
    };
    assert_eq!(
        third_sent.to_molecule_bytes(),
        frames[2].clone().to_molecule_bytes()
    );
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
