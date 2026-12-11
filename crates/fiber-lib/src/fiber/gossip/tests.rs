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
