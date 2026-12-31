use super::*;
use crate::{
    fiber::{
        gossip_policy::{ByteRateLimitConfig, GossipBanConfig},
        types::ChannelUpdateChannelFlags,
    },
    tests::gen_utils::gen_rand_fiber_public_key,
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

fn signed_node_announcement_with_ip(
    seed: u8,
    timestamp: u64,
    feature_padding: usize,
    ip: &str,
) -> NodeAnnouncement {
    use fiber_types::{FeatureVector, Privkey};

    let mut privkey_bytes = [0u8; 32];
    privkey_bytes[31] = seed.max(1);
    let privkey = Privkey::from(privkey_bytes);
    let pubkey = privkey.pubkey();
    let peer_id = PeerId::from_public_key(&crate::fiber::types::pubkey_to_tentacle(pubkey));
    let addr: tentacle::multiaddr::Multiaddr =
        format!("/ip4/{ip}/tcp/8228/p2p/{}", peer_id.to_base58())
            .parse()
            .expect("valid multiaddr");
    NodeAnnouncement::new_signed(
        "test-node".into(),
        FeatureVector::from(vec![0u8; feature_padding]),
        vec![addr],
        &privkey,
        get_chain_hash(),
        timestamp,
        0,
        Default::default(),
        "0.11.0".to_string(),
    )
}

fn signed_node_announcement(seed: u8, timestamp: u64, feature_padding: usize) -> NodeAnnouncement {
    signed_node_announcement_with_ip(seed, timestamp, feature_padding, "1.2.3.4")
}

fn signed_private_node_announcement(
    seed: u8,
    timestamp: u64,
    feature_padding: usize,
) -> NodeAnnouncement {
    signed_node_announcement_with_ip(seed, timestamp, feature_padding, "127.0.0.1")
}

fn oversized_channel_announcement(seed: u8, script_args_len: usize) -> ChannelAnnouncement {
    use ckb_types::{
        packed::{OutPoint, Script},
        prelude::{Builder, Pack},
    };
    use fiber_types::{Privkey, SchnorrSignature};

    let mut privkey1 = [0u8; 32];
    privkey1[31] = seed.max(1);
    let mut privkey2 = [0u8; 32];
    privkey2[30] = seed.max(1);
    let sk1 = Privkey::from(privkey1);
    let sk2 = Privkey::from(privkey2);
    let tx_hash = [seed; 32];
    let outpoint = OutPoint::new_builder()
        .tx_hash(tx_hash.pack())
        .index(0u32)
        .build();
    let script = Script::new_builder()
        .args(vec![0u8; script_args_len].pack())
        .build();
    let pk1 = sk1.pubkey();
    let pk2 = sk2.pubkey();
    let xonly = secp256k1::XOnlyPublicKey::from_slice(&pk1.0[1..33]).expect("xonly pubkey");
    let mut announcement = ChannelAnnouncement::new_unsigned(
        &pk1,
        &pk2,
        outpoint,
        get_chain_hash(),
        &xonly,
        10_000,
        Some(script),
    );
    let msg = announcement.message_to_sign();
    announcement.node1_signature = Some(sk1.sign(msg));
    announcement.node2_signature = Some(sk2.sign(msg));
    announcement.ckb_signature = Some(SchnorrSignature::from_slice(&[1u8; 64]).unwrap());
    announcement
}

struct RecordingGossipActor;

#[async_trait::async_trait]
impl Actor for RecordingGossipActor {
    type Msg = GossipActorMessage;
    type State = Arc<std::sync::Mutex<Vec<(Pubkey, GossipViolation)>>>;
    type Arguments = Self::State;

    async fn pre_start(
        &self,
        _: ActorRef<Self::Msg>,
        violations: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(violations)
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            GossipActorMessage::MaliciousPeerFound { peer, violation } => {
                state
                    .lock()
                    .expect("lock violations")
                    .push((peer, violation));
            }
            GossipActorMessage::QueryBroadcastMessages(_, _, reply) => {
                let _ = reply.send(Ok(QueryBroadcastMessagesResult {
                    id: 0,
                    messages: Vec::new(),
                    missing_queries: Vec::new(),
                }));
            }
            _ => {}
        }
        Ok(())
    }
}

struct NoopGossipActor;

#[async_trait::async_trait]
impl Actor for NoopGossipActor {
    type Msg = GossipActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        _: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }
}

struct CountingStore<S> {
    inner: S,
    get_calls: std::sync::atomic::AtomicUsize,
}

impl<S: GossipMessageStore> GossipMessageStore for CountingStore<S> {
    fn get_broadcast_messages(
        &self,
        after_cursor: &Cursor,
        limit: usize,
    ) -> Vec<BroadcastMessageWithTimestamp> {
        self.get_calls.fetch_add(1, Ordering::Relaxed);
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

    fn get_latest_node_announcement_timestamp(&self, node_id: &Pubkey) -> Option<u64> {
        self.inner.get_latest_node_announcement_timestamp(node_id)
    }

    fn delete_broadcast_message(&self, cursor: &Cursor) {
        self.inner.delete_broadcast_message(cursor);
    }

    fn save_channel_announcement(&self, timestamp: u64, channel_announcement: ChannelAnnouncement) {
        self.inner
            .save_channel_announcement(timestamp, channel_announcement);
    }

    fn save_channel_update(&self, channel_update: ChannelUpdate) {
        self.inner.save_channel_update(channel_update);
    }

    fn save_node_announcement(&self, node_announcement: NodeAnnouncement) {
        self.inner.save_node_announcement(node_announcement);
    }

    fn get_channel_timestamps_iter(&self) -> impl IntoIterator<Item = (OutPoint, [u64; 3])> {
        self.inner.get_channel_timestamps_iter()
    }

    fn delete_channel_timestamps(&self, outpoint: &OutPoint) {
        self.inner.delete_channel_timestamps(outpoint);
    }
}

#[tokio::test]
async fn test_insert_rejects_oversized_announcements_before_queueing() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let (gossip_actor, _gossip_handle) = Actor::spawn(None, NoopGossipActor, ())
        .await
        .expect("spawn noop gossip actor");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        gossip_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(shared_state),
    );
    let peer = gen_rand_fiber_public_key();
    let now = now_timestamp_as_millis_u64();

    // 1. Unsolicited passive path rejects even a validly signed oversized NodeAnnouncement with a
    //    ban violation (no unpenalized replay or inline verification DoS).
    let valid_oversized = signed_node_announcement(1, now, MAX_NODE_ANNOUNCEMENT_BYTES);
    assert!(valid_oversized.verify());
    let valid_msg = BroadcastMessage::NodeAnnouncement(valid_oversized.clone());
    assert!(broadcast_message_encoded_len(&valid_msg) > MAX_NODE_ANNOUNCEMENT_BYTES);
    let err = state
        .insert_message_to_be_saved_list(&peer, &valid_msg, false, false)
        .await
        .expect_err("oversized passive node announcement must be rejected before queueing");
    assert!(matches!(
        err,
        GossipMessageProcessingError::MessageTooLarge(_, _)
    ));
    assert_eq!(
        err.violation(),
        Some(GossipViolation::InvalidBroadcastMessage)
    );
    assert!(state.messages_to_be_saved.is_empty());

    // Requested active sync advances past a validly signed legacy oversized NodeAnnouncement
    // without banning, while rejecting duplicate replays within the same page.
    let err = state
        .insert_message_to_be_saved_list(&peer, &valid_msg, true, true)
        .await
        .expect_err("oversized active node announcement must be skipped before queueing");
    assert!(matches!(
        err,
        GossipMessageProcessingError::OversizedLegacyNodeAnnouncement(_, _)
    ));
    assert_eq!(err.violation(), None);
    let active_res = state
        .save_active_sync_messages(&peer, vec![valid_msg.clone()])
        .await;
    assert!(matches!(
        active_res,
        ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == valid_oversized.cursor()
    ));
    let duplicate_active_res = state
        .save_active_sync_messages(&peer, vec![valid_msg.clone(), valid_msg.clone()])
        .await;
    assert!(matches!(
        duplicate_active_res,
        ActiveSyncSaveMessagesResult::Rejected(GossipViolation::InvalidBroadcastMessage)
    ));

    // 2. Present-but-invalid signature oversized NodeAnnouncement incurs a ban violation even in
    //    active sync.
    let mut bad_sig = signed_node_announcement(2, now, MAX_NODE_ANNOUNCEMENT_BYTES);
    bad_sig.signature = valid_oversized.signature;
    assert!(bad_sig.signature.is_some());
    assert!(!bad_sig.verify());
    let bad_sig_msg = BroadcastMessage::NodeAnnouncement(bad_sig);
    let err = state
        .insert_message_to_be_saved_list(&peer, &bad_sig_msg, true, true)
        .await
        .expect_err("bad-signature oversized announcement must fail");
    assert!(matches!(
        err,
        GossipMessageProcessingError::MessageTooLarge(_, _)
    ));
    assert_eq!(
        err.violation(),
        Some(GossipViolation::InvalidBroadcastMessage)
    );
    assert!(state.messages_to_be_saved.is_empty());

    // 3. Future-dated oversized NodeAnnouncement preserves the MessageTooNew clock-skew penalty.
    let future_oversized = signed_node_announcement(
        3,
        now + MAX_BROADCAST_MESSAGE_TIMESTAMP_DRIFT_MILLIS + 10_000,
        MAX_NODE_ANNOUNCEMENT_BYTES,
    );
    let err = state
        .insert_message_to_be_saved_list(
            &peer,
            &BroadcastMessage::NodeAnnouncement(future_oversized),
            true,
            true,
        )
        .await
        .expect_err("future oversized announcement must fail");
    assert!(matches!(
        err,
        GossipMessageProcessingError::MessageTooNew(_, _)
    ));
    assert_eq!(
        err.violation(),
        Some(GossipViolation::PolicyRejectedMessage)
    );

    // 4. Oversized ChannelAnnouncement is rejected before queueing with ban violation.
    let oversized_ca = oversized_channel_announcement(4, MAX_CHANNEL_ANNOUNCEMENT_BYTES);
    let oversized_ca_msg = BroadcastMessage::ChannelAnnouncement(oversized_ca);
    assert!(broadcast_message_encoded_len(&oversized_ca_msg) > MAX_CHANNEL_ANNOUNCEMENT_BYTES);
    let err = state
        .insert_message_to_be_saved_list(&peer, &oversized_ca_msg, true, true)
        .await
        .expect_err("oversized channel announcement must be rejected before queueing");
    assert!(matches!(
        err,
        GossipMessageProcessingError::MessageTooLarge(_, _)
    ));
    assert_eq!(
        err.violation(),
        Some(GossipViolation::InvalidBroadcastMessage)
    );
    assert!(state.messages_to_be_saved.is_empty());

    // 5. Oversized private-only NodeAnnouncement must hit size enforcement before the
    //    private-address filter when `announce_private_addr = false`.
    let oversized_private = signed_private_node_announcement(5, now, MAX_NODE_ANNOUNCEMENT_BYTES);
    assert!(oversized_private.verify());
    let oversized_private_msg = BroadcastMessage::NodeAnnouncement(oversized_private.clone());
    assert!(broadcast_message_encoded_len(&oversized_private_msg) > MAX_NODE_ANNOUNCEMENT_BYTES);

    let err = state
        .insert_message_to_be_saved_list(&peer, &oversized_private_msg, false, false)
        .await
        .expect_err("oversized passive private announcement must fail size check");
    assert!(matches!(
        err,
        GossipMessageProcessingError::MessageTooLarge(_, _)
    ));
    assert_eq!(
        err.violation(),
        Some(GossipViolation::InvalidBroadcastMessage)
    );

    let err = state
        .insert_message_to_be_saved_list(&peer, &oversized_private_msg, true, true)
        .await
        .expect_err("oversized active valid private announcement must return legacy skip");
    assert!(matches!(
        err,
        GossipMessageProcessingError::OversizedLegacyNodeAnnouncement(_, _)
    ));
    assert_eq!(err.violation(), None);

    let mut bad_sig_oversized_private =
        signed_private_node_announcement(6, now, MAX_NODE_ANNOUNCEMENT_BYTES);
    bad_sig_oversized_private.signature = oversized_private.signature;
    assert!(!bad_sig_oversized_private.verify());
    let err = state
        .insert_message_to_be_saved_list(
            &peer,
            &BroadcastMessage::NodeAnnouncement(bad_sig_oversized_private),
            true,
            true,
        )
        .await
        .expect_err("oversized active bad-signature private announcement must fail size check");
    assert!(matches!(
        err,
        GossipMessageProcessingError::MessageTooLarge(_, _)
    ));
    assert_eq!(
        err.violation(),
        Some(GossipViolation::InvalidBroadcastMessage)
    );
    assert!(state.messages_to_be_saved.is_empty());
}

#[tokio::test]
async fn test_private_address_node_announcement_passive_cache_and_budget() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let violations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (gossip_actor, _gossip_handle) =
        Actor::spawn(None, RecordingGossipActor, Arc::clone(&violations))
            .await
            .expect("spawn recording gossip actor");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store.clone(),
        gossip_actor.clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(shared_state),
    );
    let now = now_timestamp_as_millis_u64();

    // 1. Passive pushes ignore private-only announcements without penalty or signature verification.
    let passive_peer = gen_rand_fiber_public_key();
    let private_na = signed_private_node_announcement(10, now - 2_000, 0);
    let private_msg = BroadcastMessage::NodeAnnouncement(private_na.clone());
    for _ in 0..50 {
        let err = state
            .insert_message_to_be_saved_list(&passive_peer, &private_msg, false, false)
            .await
            .expect_err("passive private-only announcement must be ignored");
        assert!(matches!(
            err,
            GossipMessageProcessingError::PrivateAddressNodeAnnouncement(ref cursor)
                if *cursor == private_na.cursor()
        ));
        assert_eq!(
            err.violation(),
            None,
            "passive private-only announcement must not incur a gossip violation"
        );
    }
    assert_eq!(
        state
            .private_node_announcement_verifications
            .get(&passive_peer)
            .copied()
            .unwrap_or(0),
        0,
        "passive private-only announcements must not trigger signature verification"
    );
    assert!(
        !state
            .verified_private_node_announcements
            .contains(&private_node_announcement_digest(&private_na)),
        "passive private-only announcements must not populate the active-sync verification cache"
    );
    assert!(store
        .get_latest_node_announcement(&private_na.node_id)
        .is_none());

    // 2. Repeated copies of the same signed private-only announcement during active sync verify
    //    only once (intra-batch and across batches) while still advancing the cursor.
    let active_peer = gen_rand_fiber_public_key();
    let repeated_active = vec![private_msg.clone(); 25];
    let res = state
        .save_active_sync_messages(&active_peer, repeated_active.clone())
        .await;
    assert!(matches!(
        res,
        ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == private_na.cursor()
    ));
    let res_again = state
        .save_active_sync_messages(&active_peer, repeated_active)
        .await;
    assert!(matches!(
        res_again,
        ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == private_na.cursor()
    ));
    assert_eq!(
        state
            .private_node_announcement_verifications
            .get(&active_peer)
            .copied()
            .unwrap_or(0),
        1,
        "cached private-only announcement must be verified only once"
    );

    // 3. Distinct uncached private-only announcements stop verifying at the per-peer window cap
    //    and defer without penalizing an honest peer.
    let flood_peer = gen_rand_fiber_public_key();
    let mut batch = Vec::with_capacity(MAX_PENDING_GOSSIP_MESSAGES_PER_PEER + 1);
    for i in 0..=(MAX_PENDING_GOSSIP_MESSAGES_PER_PEER as u64) {
        let na = signed_private_node_announcement(11, now - 50_000 + i, 0);
        batch.push(BroadcastMessage::NodeAnnouncement(na));
    }
    let penultimate_cursor = match &batch[MAX_PENDING_GOSSIP_MESSAGES_PER_PEER - 1] {
        BroadcastMessage::NodeAnnouncement(na) => na.cursor(),
        _ => unreachable!(),
    };
    let res = state
        .save_active_sync_messages(&flood_peer, batch.clone())
        .await;
    assert!(
        matches!(
            res,
            ActiveSyncSaveMessagesResult::BudgetDeferred {
                validated_cursor: Some(ref cursor),
                retry_after,
                budget_epoch: 0,
            } if *cursor == penultimate_cursor && retry_after > Duration::ZERO
        ),
        "exhausting per-peer uncached private announcement budget must defer as BudgetDeferred, got {res:?}"
    );
    assert_eq!(
        state
            .private_node_announcement_verifications
            .get(&flood_peer)
            .copied()
            .unwrap_or(0),
        MAX_PENDING_GOSSIP_MESSAGES_PER_PEER,
        "verification must stop once the per-peer maintenance-window cap is reached"
    );
    let err = state
        .insert_message_to_be_saved_list(
            &flood_peer,
            &batch[MAX_PENDING_GOSSIP_MESSAGES_PER_PEER],
            true,
            false,
        )
        .await
        .expect_err("announcement beyond budget must be deferred");
    assert!(matches!(
        err,
        GossipMessageProcessingError::PrivateAddressVerificationBudgetExceeded
    ));
    assert_eq!(err.violation(), None);

    // Synchronize with RecordingGossipActor to confirm no violation was reported.
    let _ = ractor::call!(gossip_actor, |reply| {
        GossipActorMessage::QueryBroadcastMessages(flood_peer, Vec::new(), reply)
    })
    .expect("barrier rpc");
    assert!(
        violations.lock().expect("lock violations").is_empty(),
        "passive ignores and budget exhaustion must not report any peer violations"
    );
}

#[tokio::test]
async fn test_private_address_node_announcement_actor_passive_non_penalty_and_tick_reset() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let violations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (gossip_actor, _gossip_handle) =
        Actor::spawn(None, RecordingGossipActor, Arc::clone(&violations))
            .await
            .expect("spawn recording gossip actor");
    let (store_actor, _store_handle) = Actor::spawn(
        None,
        ExtendedGossipMessageStoreActor::new(),
        (
            Duration::from_secs(3_600),
            false,
            ChannelUpdateRateLimitConfig::default(),
            store,
            gossip_actor.clone(),
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            MockCkbChainClient::new(shared_state),
        ),
    )
    .await
    .expect("spawn extended gossip store actor");

    let now = now_timestamp_as_millis_u64();

    // 1. Repeated passive SaveMessages pushes of private-only announcements must not report any
    //    MaliciousPeerFound violation via error.violation().
    let passive_peer = gen_rand_fiber_public_key();
    let private_na = signed_private_node_announcement(20, now - 2_000, 0);
    for _ in 0..5 {
        store_actor
            .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
                passive_peer,
                vec![BroadcastMessage::NodeAnnouncement(private_na.clone()); 10],
            ))
            .expect("send SaveMessages");
    }

    // 2. Exhaust the per-peer active-sync private verification budget -> returns BudgetDeferred
    //    with the validated prefix cursor and no peer violation.
    let active_peer = gen_rand_fiber_public_key();
    let mut batch = Vec::with_capacity(MAX_PENDING_GOSSIP_MESSAGES_PER_PEER + 1);
    for i in 0..=(MAX_PENDING_GOSSIP_MESSAGES_PER_PEER as u64) {
        let na = signed_private_node_announcement(21, now - 50_000 + i, 0);
        batch.push(BroadcastMessage::NodeAnnouncement(na));
    }
    let penultimate_cursor = match &batch[MAX_PENDING_GOSSIP_MESSAGES_PER_PEER - 1] {
        BroadcastMessage::NodeAnnouncement(na) => na.cursor(),
        _ => unreachable!(),
    };
    let last_announcement = batch[MAX_PENDING_GOSSIP_MESSAGES_PER_PEER].clone();
    let last_cursor = match &last_announcement {
        BroadcastMessage::NodeAnnouncement(na) => na.cursor(),
        _ => unreachable!(),
    };
    let res = ractor::call!(
        store_actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        active_peer,
        batch
    )
    .expect("save active sync batch");
    assert!(
        matches!(
            res,
            ActiveSyncSaveMessagesResult::BudgetDeferred {
                validated_cursor: Some(ref cursor),
                retry_after,
                budget_epoch: 0,
            } if *cursor == penultimate_cursor && retry_after > Duration::ZERO
        ),
        "exceeding per-peer verification budget must defer as BudgetDeferred with validated prefix cursor, got {res:?}"
    );

    // 3. Triggering Tick must reset `private_node_announcement_verifications` so a subsequent
    //    uncached private-only announcement advances the active-sync cursor.
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send Tick");
    let res_after_tick = ractor::call!(
        store_actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        active_peer,
        vec![last_announcement]
    )
    .expect("save active sync after tick");
    assert!(
        matches!(
            res_after_tick,
            ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == last_cursor
        ),
        "Tick must clear private_node_announcement_verifications and allow subsequent cursor advancement"
    );

    let _ = ractor::call!(gossip_actor, |reply| {
        GossipActorMessage::QueryBroadcastMessages(passive_peer, Vec::new(), reply)
    })
    .expect("barrier rpc");
    assert!(
        violations.lock().expect("lock violations").is_empty(),
        "passive SaveMessages and active-sync budget defer must not report any peer violations"
    );
}

#[test]
fn test_passive_filter_results_respect_frame_limit_and_default_burst() {
    let now = now_timestamp_as_millis_u64();
    let messages: Vec<BroadcastMessageWithTimestamp> = (1..=60u8)
        .map(|i| {
            BroadcastMessageWithTimestamp::NodeAnnouncement(signed_node_announcement(
                i,
                now.saturating_sub(60_000) + i as u64,
                3_500,
            ))
        })
        .collect();
    let updates = GossipMessageUpdates::new(messages);

    // Passing usize::MAX must still clamp each encoded frame to MAX_SERVICE_PROTOCOAL_DATA_SIZE.
    let max_batches = updates.create_broadcast_messages_filter_results_with_limit(usize::MAX);
    assert!(max_batches.len() > 1);
    assert_eq!(
        max_batches.iter().map(|b| b.messages.len()).sum::<usize>(),
        60
    );
    for batch in &max_batches {
        let bytes = GossipMessage::BroadcastMessagesFilterResult(batch.clone())
            .to_molecule_bytes()
            .len();
        assert!(bytes <= MAX_SERVICE_PROTOCOAL_DATA_SIZE);
    }

    // Default packing caps each frame to MAX_OUTBOUND_GOSSIP_FRAME_BYTES (64 KiB),
    // so consecutive frames pass through default GossipPolicyState without dropping batch 1.
    let default_batches = updates.create_broadcast_messages_filter_results();
    assert!(default_batches.len() >= 3);
    let mut policy = GossipPolicyState::default();
    let mut delayed = DelayedGossipMessageQueue::new(policy.outbound_delay_queue_capacity());
    let peer = gen_rand_fiber_public_key();
    for (idx, batch) in default_batches.iter().take(2).enumerate() {
        let msg = GossipMessage::BroadcastMessagesFilterResult(batch.clone());
        let encoded_len = msg.clone().to_molecule_bytes().len();
        assert!(encoded_len <= MAX_OUTBOUND_GOSSIP_FRAME_BYTES);
        let outcome = reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, msg, 0);
        assert!(
            outcome.is_ok(),
            "consecutive passive frame {idx} ({encoded_len} B) must not be dropped under default burst"
        );
    }

    // A custom burst smaller than a single valid announcement must still emit the singleton frame.
    let single = GossipMessageUpdates::new(vec![BroadcastMessageWithTimestamp::NodeAnnouncement(
        signed_node_announcement(77, now, 2_500),
    )]);
    let single_batches = single.create_broadcast_messages_filter_results_with_limit(1_500);
    assert_eq!(single_batches.len(), 1);
    assert_eq!(single_batches[0].messages.len(), 1);
}

#[test]
fn test_active_get_bounds_frame_size_and_skips_legacy_oversized_records() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let base_ts = now_timestamp_as_millis_u64().saturating_sub(100_000);

    // 15 legacy oversized NodeAnnouncements followed by 40 valid ~3.5 KiB NodeAnnouncements.
    for i in 1..=15u8 {
        store.save_node_announcement(signed_node_announcement(
            i,
            base_ts + i as u64,
            MAX_NODE_ANNOUNCEMENT_BYTES,
        ));
    }
    for i in 16..=55u8 {
        store.save_node_announcement(signed_node_announcement(i, base_ts + i as u64, 3_500));
    }

    let counting = CountingStore {
        inner: store,
        get_calls: std::sync::atomic::AtomicUsize::new(0),
    };
    let policy = GossipPolicyState::default();
    let frame_limit = outbound_frame_byte_limit(&policy);

    // count = 1 must skip all 15 legacy oversized records in a single DB scan and return 1 valid record.
    let first =
        bounded_get_broadcast_messages_result(1, &counting, &Cursor::default(), 1, frame_limit);
    assert_eq!(first.messages.len(), 1);
    assert_eq!(counting.get_calls.load(Ordering::Relaxed), 1);

    // Two consecutive packed pages stay <= 64 KiB and pass through default GossipPolicyState.
    let page1 =
        bounded_get_broadcast_messages_result(2, &counting, &Cursor::default(), 100, frame_limit);
    assert!(!page1.messages.is_empty());
    assert!(page1.messages.len() < 25);
    let page1_msg = GossipMessage::GetBroadcastMessagesResult(page1.clone());
    assert!(page1_msg.clone().to_molecule_bytes().len() <= MAX_OUTBOUND_GOSSIP_FRAME_BYTES);

    let last_cursor = match page1.messages.last().expect("non-empty page") {
        BroadcastMessage::NodeAnnouncement(na) => na.cursor(),
        _ => unreachable!(),
    };
    let page2 = bounded_get_broadcast_messages_result(3, &counting, &last_cursor, 100, frame_limit);
    assert!(!page2.messages.is_empty());
    let page2_msg = GossipMessage::GetBroadcastMessagesResult(page2);
    assert!(page2_msg.clone().to_molecule_bytes().len() <= MAX_OUTBOUND_GOSSIP_FRAME_BYTES);

    let mut live_policy = GossipPolicyState::default();
    let mut delayed = DelayedGossipMessageQueue::new(live_policy.outbound_delay_queue_capacity());
    let peer = gen_rand_fiber_public_key();
    assert!(
        reserve_or_delay_outbound_message(&mut live_policy, &mut delayed, &peer, page1_msg, 0)
            .expect("page1 admitted")
            .is_some()
    );
    assert!(
        reserve_or_delay_outbound_message(&mut live_policy, &mut delayed, &peer, page2_msg, 0)
            .expect("page2 delayed cleanly under default burst")
            .is_none()
    );
}

#[test]
fn test_query_result_bounds_repeated_queries_and_fits_honest_dependency_batch() {
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let base_ts = now_timestamp_as_millis_u64().saturating_sub(100_000);
    let frame_limit = outbound_frame_byte_limit(&GossipPolicyState::default());

    // Store MAX_DEPENDENCY_QUERIES_PER_REQUEST distinct near-max ChannelAnnouncements (~3.5 KiB each).
    let mut dep_queries = Vec::new();
    for i in 1..=(MAX_DEPENDENCY_QUERIES_PER_REQUEST as u8) {
        let ca = oversized_channel_announcement(
            i,
            fiber_types::MAX_CHANNEL_ANNOUNCEMENT_UDT_SCRIPT_BYTES - 100,
        );
        assert!(
            broadcast_message_encoded_len(&BroadcastMessage::ChannelAnnouncement(ca.clone()))
                <= MAX_CHANNEL_ANNOUNCEMENT_BYTES
        );
        dep_queries.push(BroadcastMessageQuery {
            flags: BroadcastMessageQueryFlags::ChannelAnnouncement,
            channel_outpoint: ca.channel_outpoint.clone(),
        });
        store.save_channel_announcement(base_ts + i as u64, ca);
    }

    // Honest dependency query batch always fits in a single frame with zero missing queries.
    let dep_reply =
        bounded_query_broadcast_messages_result(1, &store, dep_queries.clone(), frame_limit);
    assert_eq!(dep_reply.messages.len(), MAX_DEPENDENCY_QUERIES_PER_REQUEST);
    assert!(dep_reply.missing_queries.is_empty());
    let dep_bytes = GossipMessage::QueryBroadcastMessagesResult(dep_reply)
        .to_molecule_bytes()
        .len();
    assert!(dep_bytes <= MAX_OUTBOUND_GOSSIP_FRAME_BYTES);

    // 1,000 repeated queries for one valid ChannelAnnouncement stay within the frame budget
    // and report omitted entries in missing_queries.
    let repeated_queries = vec![dep_queries[0].clone(); MAX_NUM_OF_BROADCAST_MESSAGES as usize];
    let repeated_reply =
        bounded_query_broadcast_messages_result(2, &store, repeated_queries, frame_limit);
    assert!(!repeated_reply.messages.is_empty());
    assert_eq!(
        repeated_reply.messages.len() + repeated_reply.missing_queries.len(),
        MAX_NUM_OF_BROADCAST_MESSAGES as usize
    );
    let repeated_bytes = GossipMessage::QueryBroadcastMessagesResult(repeated_reply)
        .to_molecule_bytes()
        .len();
    assert!(repeated_bytes <= MAX_OUTBOUND_GOSSIP_FRAME_BYTES);
}

#[test]
fn test_reserve_or_delay_rejects_oversized_gossip_frame() {
    let now = now_timestamp_as_millis_u64();
    let oversized_batch = BroadcastMessagesFilterResult::new(
        (1..=40u8)
            .map(|i| {
                BroadcastMessage::NodeAnnouncement(signed_node_announcement(
                    i,
                    now + i as u64,
                    3_600,
                ))
            })
            .collect(),
    );
    let msg = GossipMessage::BroadcastMessagesFilterResult(oversized_batch);
    assert!(msg.clone().to_molecule_bytes().len() > MAX_SERVICE_PROTOCOAL_DATA_SIZE);

    let mut policy = GossipPolicyState::default();
    let mut delayed = DelayedGossipMessageQueue::new(policy.outbound_delay_queue_capacity());
    let peer = gen_rand_fiber_public_key();
    assert!(
        reserve_or_delay_outbound_message(&mut policy, &mut delayed, &peer, msg, 0).is_err(),
        "outbound payloads above MAX_SERVICE_PROTOCOAL_DATA_SIZE must be rejected before queueing"
    );
    assert!(delayed.messages.is_empty());
}

struct TimeoutQueryGossipActor {
    query_calls: Arc<std::sync::atomic::AtomicUsize>,
    total_queried_items: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl Actor for TimeoutQueryGossipActor {
    type Msg = GossipActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        if let GossipActorMessage::QueryBroadcastMessages(_, queries, reply) = message {
            self.query_calls.fetch_add(1, Ordering::Relaxed);
            self.total_queried_items
                .fetch_add(queries.len(), Ordering::Relaxed);
            let _ = reply.send(Err(GossipError::Timeout));
        }
        Ok(())
    }
}

struct QueryDoneWaiter {
    done_tx: Arc<tokio::sync::Mutex<Option<oneshot::Sender<QueryResult>>>>,
}

#[async_trait::async_trait]
impl Actor for QueryDoneWaiter {
    type Msg = ExtendedGossipMessageStoreMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        if let ExtendedGossipMessageStoreMessage::QueryTaskDone(result) = message {
            if let Some(tx) = self.done_tx.lock().await.take() {
                let _ = tx.send(result);
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn test_spawn_query_tasks_deduplicates_globally_breaks_on_timeout_and_limits_peer() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
    use crate::fiber::types::new_channel_update_unsigned;
    use ckb_types::{
        packed::OutPoint,
        prelude::{Builder, Pack},
    };

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let query_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let total_queried_items = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (gossip_actor, _gossip_handle) = Actor::spawn(
        None,
        TimeoutQueryGossipActor {
            query_calls: query_calls.clone(),
            total_queried_items: total_queried_items.clone(),
        },
        (),
    )
    .await
    .expect("spawn timeout gossip actor");
    let (done_tx, done_rx) = oneshot::channel();
    let (store_actor, _store_handle) = Actor::spawn(
        None,
        QueryDoneWaiter {
            done_tx: Arc::new(tokio::sync::Mutex::new(Some(done_tx))),
        },
        (),
    )
    .await
    .expect("spawn query done waiter");

    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        gossip_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(shared_state),
    );
    let peer = gen_rand_fiber_public_key();
    let now = now_timestamp_as_millis_u64();

    // Insert 40 updates referencing 20 distinct outpoints (2 updates per outpoint).
    // Global grouping yields 20 unique outpoints (2 chunks of 15 + 5), and the first timeout
    // must break immediately so only 1 QueryBroadcastMessages call is sent.
    let pending = state.messages_to_be_saved.entry(peer).or_default();
    for outpoint_idx in 0..20u8 {
        let outpoint = OutPoint::new_builder()
            .tx_hash([outpoint_idx + 1; 32].pack())
            .index(0u32)
            .build();
        for ts_offset in 0..2u64 {
            let update = new_channel_update_unsigned(
                outpoint.clone(),
                now + ts_offset * 2,
                fiber_types::ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                ChannelUpdateChannelFlags::empty(),
                42,
                42,
                42,
            );
            pending.insert(BroadcastMessage::ChannelUpdate(update));
        }
    }

    state.spawn_query_tasks(&store_actor);
    assert_eq!(state.num_query_tasks_running, 1);
    assert!(state.in_flight_query_peers.contains(&peer));

    // Re-inserting another update for the same peer while its query task is in flight must not
    // spawn a second concurrent task for that peer.
    let extra_outpoint = OutPoint::new_builder()
        .tx_hash([99u8; 32].pack())
        .index(0u32)
        .build();
    state
        .messages_to_be_saved
        .entry(peer)
        .or_default()
        .insert(BroadcastMessage::ChannelUpdate(
            new_channel_update_unsigned(
                extra_outpoint,
                now + 100,
                fiber_types::ChannelUpdateMessageFlags::UPDATE_OF_NODE1,
                ChannelUpdateChannelFlags::empty(),
                42,
                42,
                42,
            ),
        ));
    state.spawn_query_tasks(&store_actor);
    assert_eq!(state.num_query_tasks_running, 1);

    let done = done_rx.await.expect("query task finishes");
    assert!(!done.is_success);
    assert_eq!(query_calls.load(Ordering::Relaxed), 1);
    assert_eq!(
        total_queried_items.load(Ordering::Relaxed),
        MAX_DEPENDENCY_QUERIES_PER_REQUEST
    );
}

struct TickCountingGossipActor {
    ticks: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl Actor for TickCountingGossipActor {
    type Msg = GossipActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        if matches!(message, GossipActorMessage::TickNetworkMaintenance) {
            self.ticks.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    async fn handle_supervisor_evt(
        &self,
        _myself: ActorRef<Self::Msg>,
        _message: SupervisionEvent,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }
}

type MockGossipActor =
    GossipActor<crate::store::Store, crate::ckb::tests::test_utils::MockCkbChainClient>;

struct SyncSelectionContext {
    state: GossipActorState<crate::store::Store>,
    ticks: Arc<std::sync::atomic::AtomicUsize>,
    next_session_id: usize,
    // Keeps the receiving side of `state.control` open.
    _service: tentacle::service::Service<(), tentacle::secio::SecioKeyPair>,
    // The store directory. There is none on wasm.
    _dir: Box<dyn std::any::Any>,
}

impl SyncSelectionContext {
    async fn new(num_targeted_syncing_peers: usize) -> Self {
        use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

        let (store, dir) = crate::tests::test_utils::generate_store();
        let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
        let (chain_actor, _) =
            Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
                .await
                .expect("spawn mock chain actor");
        let ticks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (gossip_actor, _) = Actor::spawn(
            None,
            TickCountingGossipActor {
                ticks: ticks.clone(),
            },
            (),
        )
        .await
        .expect("spawn tick counting gossip actor");
        let latest_remote_broadcast_timestamp = Arc::new(AtomicU64::new(0));
        let policy = GossipPolicyConfig::default();
        let store = ExtendedGossipMessageStore::new(
            Duration::from_secs(3600),
            false,
            policy.inbound_channel_update.clone(),
            store,
            gossip_actor.clone(),
            latest_remote_broadcast_timestamp.clone(),
            chain_actor,
            MockCkbChainClient::new(shared_state),
            gossip_actor.get_cell(),
        )
        .await;
        let service = tentacle::builder::ServiceBuilder::<tentacle::secio::SecioKeyPair>::default()
            .forever(true)
            .build(());
        let state = GossipActorState {
            store,
            control: Some(service.control().clone()),
            network_actor: None,
            peer_channel_index: PeerChannelIndex::default(),
            delayed_outbound_messages: DelayedGossipMessageQueue::new(
                policy.outbound_delay_queue_capacity,
            ),
            policy: GossipPolicyState::new(policy),
            num_targeted_active_syncing_peers: num_targeted_syncing_peers,
            num_targeted_outbound_passive_syncing_peers: num_targeted_syncing_peers,
            next_request_id: 0,
            next_active_sync_id: 0,
            myself: gossip_actor,
            next_delayed_flush_at_ms: None,
            query_reply_ports: HashMap::new(),
            peer_states: HashMap::new(),
            latest_remote_broadcast_timestamp,
        };
        Self {
            state,
            ticks,
            next_session_id: 1,
            _service: service,
            _dir: Box::new(dir),
        }
    }

    // Connects a peer that has a channel with us, so that a ban does not disconnect it.
    fn connect_channel_peer(&mut self, session_type: SessionType) -> Pubkey {
        let peer = gen_rand_fiber_public_key();
        self.state
            .peer_channel_index
            .add_channel(peer, crate::gen_rand_sha256_hash());
        self.state.peer_states.insert(
            peer,
            PeerState::new(SessionId::new(self.next_session_id), session_type),
        );
        self.next_session_id += 1;
        peer
    }

    fn set_finished_active_syncing(&mut self, peer: &Pubkey) {
        let peer_state = self.state.peer_states.get_mut(peer).expect("peer state");
        let session_id = peer_state.session_id;
        peer_state.change_sync_status(PeerSyncStatus::FinishedActiveSyncing(
            FinishedActiveSyncSession {
                session_id,
                sync_id: 0,
                finished_at_ms: now_timestamp_as_millis_u64(),
                cursor: Cursor::default(),
            },
        ));
    }

    // Records a violation that is enough for a ban, `age_ms` ago.
    fn ban(&mut self, peer: &Pubkey, age_ms: u64) {
        assert!(self.state.policy.record_violation(
            peer,
            GossipViolation::InvalidBroadcastMessage,
            now_timestamp_as_millis_u64() - age_ms,
        ));
        assert!(!self.state.should_disconnect_for_ban(peer));
    }

    fn sync_status(&self, peer: &Pubkey) -> &PeerSyncStatus {
        &self.state.peer_states[peer].sync_status
    }

    async fn update_peer_filter(&mut self, peer: &Pubkey) {
        let myself = self.state.myself.clone();
        MockGossipActor::new()
            .update_peer_filter(&mut self.state, peer, &Cursor::default(), myself)
            .await;
    }

    async fn wait_for_ticks(&self, expected: usize) {
        for _ in 0..100 {
            if self.ticks.load(Ordering::Relaxed) >= expected {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(self.ticks.load(Ordering::Relaxed), expected);
    }
}

#[tokio::test]
async fn test_banned_channel_peer_is_not_selected_for_active_syncing() {
    let mut context = SyncSelectionContext::new(3).await;
    let banned = context.connect_channel_peer(SessionType::Outbound);
    let healthy = context.connect_channel_peer(SessionType::Outbound);
    let ban_expired = context.connect_channel_peer(SessionType::Outbound);
    context.ban(&banned, 0);
    context.ban(&ban_expired, GossipBanConfig::default().duration_ms);

    let selected: HashSet<_> = context
        .state
        .peers_to_start_active_syncing()
        .into_iter()
        .collect();
    assert_eq!(selected, HashSet::from([healthy, ban_expired]));
}

#[tokio::test]
async fn test_banned_channel_peer_is_not_selected_for_passive_syncing() {
    let mut context = SyncSelectionContext::new(3).await;
    // Passive syncing starts only after active syncing with some peer has finished. The banned
    // peers can be in that state too.
    let healthy_outbound = context.connect_channel_peer(SessionType::Outbound);
    let banned_outbound = context.connect_channel_peer(SessionType::Outbound);
    context.set_finished_active_syncing(&healthy_outbound);
    context.set_finished_active_syncing(&banned_outbound);
    context.ban(&banned_outbound, 0);
    assert_eq!(
        context.state.new_outbound_peers_to_start_passive_syncing(),
        vec![healthy_outbound]
    );

    // Inbound peers are selected only when they have subscribed to us.
    let healthy_inbound = context.connect_channel_peer(SessionType::Inbound);
    let banned_inbound = context.connect_channel_peer(SessionType::Inbound);
    for peer in [healthy_inbound, banned_inbound] {
        context.update_peer_filter(&peer).await;
        context
            .state
            .peer_states
            .get_mut(&peer)
            .expect("peer state")
            .change_sync_status(PeerSyncStatus::NotSyncing());
    }
    context.ban(&banned_inbound, 0);
    assert_eq!(
        context.state.peers_to_start_mutual_passive_syncing(),
        vec![healthy_inbound]
    );
}

#[tokio::test]
async fn test_ban_stops_active_syncing_and_frees_the_slot() {
    let mut context = SyncSelectionContext::new(1).await;
    let malicious = context.connect_channel_peer(SessionType::Outbound);
    context.state.start_new_active_syncer(&malicious).await;
    let healthy = context.connect_channel_peer(SessionType::Outbound);
    let PeerSyncStatus::ActiveGet(session) = context.sync_status(&malicious) else {
        unreachable!("active syncing should have started");
    };
    let sync_actor = session.actor.clone();
    assert!(context.state.peers_to_start_active_syncing().is_empty());

    // A violation below the ban threshold does not stop the syncing.
    context
        .state
        .handle_malicious_peer_found(&malicious, GossipViolation::PolicyRejectedMessage)
        .await;
    assert!(context.sync_status(&malicious).is_active_syncing());

    for _ in 0..2 {
        context
            .state
            .handle_malicious_peer_found(&malicious, GossipViolation::InvalidSyncResponse)
            .await;
        assert!(matches!(
            context.sync_status(&malicious),
            PeerSyncStatus::NotSyncing()
        ));
    }
    sync_actor
        .wait(Some(Duration::from_secs(5)))
        .await
        .expect("active syncing actor should stop");
    assert_eq!(context.state.peers_to_start_active_syncing(), vec![healthy]);
    // Only the first violation freed a slot, so only that one asks for a new selection.
    context.wait_for_ticks(1).await;
}

#[tokio::test]
async fn test_ban_stops_passive_syncing_and_frees_the_slot() {
    let mut context = SyncSelectionContext::new(1).await;
    let malicious = context.connect_channel_peer(SessionType::Outbound);
    context.state.start_passive_syncer(&malicious).await;
    assert!(context.sync_status(&malicious).is_passive_syncing());
    let healthy = context.connect_channel_peer(SessionType::Outbound);
    context.set_finished_active_syncing(&healthy);
    assert!(context.state.peers_to_start_passive_syncing().is_empty());

    context
        .state
        .handle_malicious_peer_found(&malicious, GossipViolation::InvalidBroadcastMessage)
        .await;
    assert_eq!(
        context.state.peers_to_start_passive_syncing(),
        vec![healthy]
    );
    context.wait_for_ticks(1).await;
}

#[tokio::test]
async fn test_filter_update_does_not_start_passive_syncing_with_banned_peer() {
    let mut context = SyncSelectionContext::new(1).await;
    let healthy = context.connect_channel_peer(SessionType::Inbound);
    let banned = context.connect_channel_peer(SessionType::Inbound);
    context.ban(&banned, 0);

    context.update_peer_filter(&healthy).await;
    context.update_peer_filter(&banned).await;
    assert!(context.sync_status(&healthy).is_passive_syncing());
    assert!(!context.sync_status(&banned).is_passive_syncing());
}

#[derive(Clone, Copy)]
enum ScriptedCellLiveness {
    Live,
    Spent,
    RpcError,
}

#[derive(Default)]
struct ScriptedChainState {
    txs: HashMap<ckb_types::H256, (ckb_types::core::TransactionView, fiber_types::Hash256)>,
    default_liveness: HashMap<OutPoint, ScriptedCellLiveness>,
    queued_liveness: HashMap<OutPoint, VecDeque<ScriptedCellLiveness>>,
}

#[derive(Clone, Default)]
struct ScriptedLivenessChainClient {
    state: Arc<std::sync::Mutex<ScriptedChainState>>,
    live_cell_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScriptedLivenessChainClient {
    fn insert_channel(&self, ch: &ChannelTestContext, default: ScriptedCellLiveness) {
        use ckb_types::prelude::Unpack;
        let mut s = self.state.lock().expect("lock scripted chain state");
        s.txs.insert(
            ch.funding_tx.hash().unpack(),
            (ch.funding_tx.clone(), fiber_types::Hash256::from([7u8; 32])),
        );
        s.default_liveness
            .insert(ch.channel_outpoint().clone(), default);
    }

    fn set_default_liveness(&self, outpoint: &OutPoint, liveness: ScriptedCellLiveness) {
        let mut s = self.state.lock().expect("lock scripted chain state");
        s.queued_liveness.remove(outpoint);
        s.default_liveness.insert(outpoint.clone(), liveness);
    }

    fn push_liveness(&self, outpoint: &OutPoint, liveness: ScriptedCellLiveness) {
        self.state
            .lock()
            .expect("lock scripted chain state")
            .queued_liveness
            .entry(outpoint.clone())
            .or_default()
            .push_back(liveness);
    }

    fn reset_live_cell_calls(&self) {
        self.live_cell_calls.store(0, Ordering::SeqCst);
    }

    fn live_cell_calls(&self) -> usize {
        self.live_cell_calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl crate::ckb::client::CkbChainClient for ScriptedLivenessChainClient {
    async fn get_transaction(
        &self,
        hash: ckb_types::H256,
    ) -> Result<crate::ckb::GetTxResponse, anyhow::Error> {
        Ok(
            match self
                .state
                .lock()
                .expect("lock scripted chain state")
                .txs
                .get(&hash)
                .cloned()
            {
                Some((tx, block_hash)) => crate::ckb::GetTxResponse {
                    transaction: Some(tx),
                    tx_status: ckb_types::core::tx_pool::TxStatus::Committed(
                        1,
                        block_hash.into(),
                        0,
                    ),
                },
                None => crate::ckb::GetTxResponse::default(),
            },
        )
    }

    async fn get_cells(
        &self,
        _: ckb_sdk::rpc::ckb_indexer::SearchKey,
        _: ckb_sdk::rpc::ckb_indexer::Order,
        _: u32,
        _: Option<ckb_jsonrpc_types::JsonBytes>,
    ) -> Result<ckb_sdk::rpc::ckb_indexer::Pagination<ckb_sdk::rpc::ckb_indexer::Cell>, anyhow::Error>
    {
        Ok(ckb_sdk::rpc::ckb_indexer::Pagination {
            objects: Vec::new(),
            last_cursor: ckb_jsonrpc_types::JsonBytes::default(),
        })
    }

    async fn get_transactions(
        &self,
        _: ckb_sdk::rpc::ckb_indexer::SearchKey,
        _: ckb_sdk::rpc::ckb_indexer::Order,
        _: u32,
        _: Option<ckb_jsonrpc_types::JsonBytes>,
    ) -> Result<ckb_sdk::rpc::ckb_indexer::Pagination<ckb_sdk::rpc::ckb_indexer::Tx>, anyhow::Error>
    {
        Ok(ckb_sdk::rpc::ckb_indexer::Pagination {
            objects: Vec::new(),
            last_cursor: ckb_jsonrpc_types::JsonBytes::default(),
        })
    }

    async fn get_block_timestamp(
        &self,
        _: fiber_types::Hash256,
    ) -> Result<Option<u64>, anyhow::Error> {
        Ok(Some(1_000))
    }

    async fn get_shutdown_tx(
        &self,
        _: ckb_types::packed::Script,
    ) -> Result<Option<crate::ckb::client::GetShutdownTxResponse>, anyhow::Error> {
        Ok(None)
    }

    async fn get_live_cell(
        &self,
        out_point: OutPoint,
        with_data: bool,
    ) -> Result<ckb_jsonrpc_types::CellWithStatus, anyhow::Error> {
        use ckb_types::prelude::Unpack;
        self.live_cell_calls.fetch_add(1, Ordering::SeqCst);
        let mut s = self.state.lock().expect("lock scripted chain state");
        let liveness = s
            .queued_liveness
            .get_mut(&out_point)
            .and_then(VecDeque::pop_front)
            .or_else(|| s.default_liveness.get(&out_point).copied())
            .unwrap_or(ScriptedCellLiveness::Spent);
        match liveness {
            ScriptedCellLiveness::Live => {
                let tx_hash = out_point.tx_hash().unpack();
                let (tx, block_hash) = s
                    .txs
                    .get(&tx_hash)
                    .ok_or_else(|| anyhow::anyhow!("missing funding transaction"))?;
                let output_index: u32 = out_point.index().unpack();
                let output = tx
                    .outputs()
                    .get(output_index as usize)
                    .ok_or_else(|| anyhow::anyhow!("missing funding output"))?;
                let data = if with_data {
                    tx.outputs_data().get(output_index as usize).map(|data| {
                        let content = data.raw_data();
                        ckb_jsonrpc_types::CellData {
                            hash: ckb_types::H256::from(ckb_hash::blake2b_256(&content)),
                            content: ckb_jsonrpc_types::JsonBytes::from_vec(content.to_vec()),
                        }
                    })
                } else {
                    None
                };
                Ok(ckb_jsonrpc_types::CellWithStatus {
                    cell: Some(ckb_jsonrpc_types::CellInfo {
                        output: output.clone().into(),
                        data,
                    }),
                    status: "live".to_owned(),
                    block_hash: Some((*block_hash).into()),
                })
            }
            ScriptedCellLiveness::Spent => Ok(ckb_jsonrpc_types::CellWithStatus {
                cell: None,
                status: "unknown".to_owned(),
                block_hash: None,
            }),
            ScriptedCellLiveness::RpcError => {
                Err(anyhow::anyhow!("injected transient get_live_cell error"))
            }
        }
    }
}

struct QueryRespondingGossipActor {
    violations: Arc<std::sync::Mutex<Vec<(Pubkey, GossipViolation)>>>,
    query_calls: Arc<std::sync::atomic::AtomicUsize>,
    announcements_by_outpoint: Arc<HashMap<OutPoint, ChannelAnnouncement>>,
}

#[async_trait::async_trait]
impl Actor for QueryRespondingGossipActor {
    type Msg = GossipActorMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(&self, _: ActorRef<Self::Msg>, _: ()) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _: ActorRef<Self::Msg>,
        message: Self::Msg,
        _: &mut (),
    ) -> Result<(), ActorProcessingErr> {
        match message {
            GossipActorMessage::MaliciousPeerFound { peer, violation } => {
                self.violations
                    .lock()
                    .expect("lock violations")
                    .push((peer, violation));
            }
            GossipActorMessage::QueryBroadcastMessages(_, queries, reply) => {
                if !queries.is_empty() {
                    self.query_calls.fetch_add(1, Ordering::SeqCst);
                }
                let mut messages = Vec::new();
                let mut missing_queries = Vec::new();
                for (index, query) in queries.iter().enumerate() {
                    if let Some(ca) = self.announcements_by_outpoint.get(&query.channel_outpoint) {
                        messages.push(BroadcastMessage::ChannelAnnouncement(ca.clone()));
                    } else {
                        missing_queries.push(index as u16);
                    }
                }
                let _ = reply.send(Ok(QueryBroadcastMessagesResult {
                    id: 0,
                    messages,
                    missing_queries,
                }));
            }
            _ => {}
        }
        Ok(())
    }
}

async fn flush_store_actor(store_actor: &ActorRef<ExtendedGossipMessageStoreMessage>) {
    let _ = ractor::call!(store_actor, |reply| {
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages(
            gen_rand_fiber_public_key(),
            Vec::new(),
            reply,
        )
    })
    .expect("store actor barrier rpc");
}

async fn flush_gossip_actor(gossip_actor: &ActorRef<GossipActorMessage>) {
    let _ = ractor::call!(gossip_actor, |reply| {
        GossipActorMessage::QueryBroadcastMessages(gen_rand_fiber_public_key(), Vec::new(), reply)
    })
    .expect("gossip actor barrier rpc");
}

#[tokio::test]
async fn test_prune_recheck_complete_does_not_ban_honest_peer_or_double_verify_deferred_ca() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state))
            .await
            .expect("spawn mock chain actor");
    let chain_client = ScriptedLivenessChainClient::default();

    let ch = ChannelTestContext::gen().await;
    let op = ch.channel_outpoint().clone();
    // 1st get_live_cell returns a transient RPC error; subsequent calls report the cell spent.
    chain_client.insert_channel(&ch, ScriptedCellLiveness::Spent);
    chain_client.push_liveness(&op, ScriptedCellLiveness::RpcError);

    let violations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let query_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (gossip_actor, _gossip_handle) = Actor::spawn(
        None,
        QueryRespondingGossipActor {
            violations: Arc::clone(&violations),
            query_calls: Arc::clone(&query_calls),
            announcements_by_outpoint: Arc::new(HashMap::from([(
                op.clone(),
                ch.channel_announcement.clone(),
            )])),
        },
        (),
    )
    .await
    .expect("spawn gossip actor");

    let (store_actor, _store_handle) = Actor::spawn(
        None,
        ExtendedGossipMessageStoreActor::new(),
        (
            Duration::from_secs(3_600),
            true,
            ChannelUpdateRateLimitConfig::default(),
            store.clone(),
            gossip_actor.clone(),
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            chain_client.clone(),
        ),
    )
    .await
    .expect("spawn store actor");

    let honest_peer = gen_rand_fiber_public_key();
    let cu = ch.create_channel_update_of_node1(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now_timestamp_as_millis_u64()),
    );
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            honest_peer,
            vec![
                BroadcastMessage::ChannelAnnouncement(ch.channel_announcement.clone()),
                BroadcastMessage::ChannelUpdate(cu),
            ],
        ))
        .expect("send SaveMessages");
    flush_store_actor(&store_actor).await;

    // Tick 1: Pass 1 hits transient RpcError and defers CA. Pass 2 must NOT synchronously
    // re-verify the deferred CA (which would see Spent without caching/dropping CU and ban peer).
    chain_client.reset_live_cell_calls();
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send Tick 1");
    flush_store_actor(&store_actor).await;
    flush_gossip_actor(&gossip_actor).await;

    assert_eq!(
        chain_client.live_cell_calls(),
        1,
        "a single tick must issue at most 1 get_live_cell lookup per deferred ChannelAnnouncement"
    );
    assert!(
        violations.lock().expect("lock violations").is_empty(),
        "transient RPC error on a stale channel must not penalize an honest peer"
    );
    assert_eq!(
        query_calls.load(Ordering::SeqCst),
        0,
        "buffered ChannelAnnouncement must suppress dependency queries for its ChannelUpdate"
    );

    // Tick 2: Pass 1 now observes the spent cell as StaleChannelAnnouncement, drops CA and its
    // dependent CU cleanly, and still reports zero violations.
    chain_client.reset_live_cell_calls();
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send Tick 2");
    flush_store_actor(&store_actor).await;
    flush_gossip_actor(&gossip_actor).await;

    assert!(
        violations.lock().expect("lock violations").is_empty(),
        "settling a stale ChannelAnnouncement and its pending ChannelUpdate must not penalize peer"
    );
    assert!(store.get_latest_channel_announcement(&op).is_none());
    assert!(store.get_latest_channel_update(&op, true).is_none());

    // Tick 3: Both CA and CU have been dropped; no further CKB lookups or queries occur.
    chain_client.reset_live_cell_calls();
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send Tick 3");
    flush_store_actor(&store_actor).await;
    flush_gossip_actor(&gossip_actor).await;

    assert_eq!(chain_client.live_cell_calls(), 0);
    assert_eq!(query_calls.load(Ordering::SeqCst), 0);
    assert!(violations.lock().expect("lock violations").is_empty());
}

#[tokio::test]
async fn test_prune_recheck_complete_persists_channel_update_when_ca_persists_in_pass1() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state))
            .await
            .expect("spawn mock chain actor");
    let chain_client = ScriptedLivenessChainClient::default();

    let live_ch = ChannelTestContext::gen().await;
    let deferred_ch = ChannelTestContext::gen().await;
    let live_op = live_ch.channel_outpoint().clone();
    let deferred_op = deferred_ch.channel_outpoint().clone();
    chain_client.insert_channel(&live_ch, ScriptedCellLiveness::Live);
    chain_client.insert_channel(&deferred_ch, ScriptedCellLiveness::RpcError);

    let violations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (gossip_actor, _gossip_handle) =
        Actor::spawn(None, RecordingGossipActor, Arc::clone(&violations))
            .await
            .expect("spawn recording gossip actor");

    let (store_actor, _store_handle) = Actor::spawn(
        None,
        ExtendedGossipMessageStoreActor::new(),
        (
            Duration::from_secs(3_600),
            true,
            ChannelUpdateRateLimitConfig::default(),
            store.clone(),
            gossip_actor.clone(),
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            chain_client.clone(),
        ),
    )
    .await
    .expect("spawn store actor");

    let peer = gen_rand_fiber_public_key();
    let now = now_timestamp_as_millis_u64();
    let live_cu = live_ch.create_channel_update_of_node1(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );
    let deferred_cu = deferred_ch.create_channel_update_of_node1(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            peer,
            vec![
                BroadcastMessage::ChannelAnnouncement(live_ch.channel_announcement.clone()),
                BroadcastMessage::ChannelUpdate(live_cu.clone()),
                BroadcastMessage::ChannelAnnouncement(deferred_ch.channel_announcement.clone()),
                BroadcastMessage::ChannelUpdate(deferred_cu),
            ],
        ))
        .expect("send SaveMessages");
    flush_store_actor(&store_actor).await;

    // In a single tick, live_ch's CA persists in Pass 1 and its CU persists in Pass 2,
    // while deferred_ch's CA is checked only once (total 2 live-cell lookups, not 3).
    chain_client.reset_live_cell_calls();
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send Tick");
    flush_store_actor(&store_actor).await;
    flush_gossip_actor(&gossip_actor).await;

    assert_eq!(chain_client.live_cell_calls(), 2);
    assert!(store.get_latest_channel_announcement(&live_op).is_some());
    assert_eq!(
        store.get_latest_channel_update(&live_op, true),
        Some(live_cu)
    );
    assert!(store
        .get_latest_channel_announcement(&deferred_op)
        .is_none());
    assert!(store
        .get_latest_channel_update(&deferred_op, true)
        .is_none());
    assert!(violations.lock().expect("lock violations").is_empty());
}

#[tokio::test]
async fn test_spawn_query_tasks_skips_channel_updates_with_buffered_announcement() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state))
            .await
            .expect("spawn mock chain actor");
    let chain_client = ScriptedLivenessChainClient::default();

    let ch1 = ChannelTestContext::gen().await;
    let ch2 = ChannelTestContext::gen().await;
    let ch3 = ChannelTestContext::gen().await;
    let op1 = ch1.channel_outpoint().clone();
    let op2 = ch2.channel_outpoint().clone();
    let op3 = ch3.channel_outpoint().clone();
    chain_client.insert_channel(&ch1, ScriptedCellLiveness::RpcError);
    chain_client.insert_channel(&ch2, ScriptedCellLiveness::RpcError);
    chain_client.insert_channel(&ch3, ScriptedCellLiveness::Live);

    let violations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let query_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (gossip_actor, _gossip_handle) = Actor::spawn(
        None,
        QueryRespondingGossipActor {
            violations: Arc::clone(&violations),
            query_calls: Arc::clone(&query_calls),
            announcements_by_outpoint: Arc::new(HashMap::from([
                (op1.clone(), ch1.channel_announcement.clone()),
                (op2.clone(), ch2.channel_announcement.clone()),
                (op3.clone(), ch3.channel_announcement.clone()),
            ])),
        },
        (),
    )
    .await
    .expect("spawn gossip actor");

    let (store_actor, _store_handle) = Actor::spawn(
        None,
        ExtendedGossipMessageStoreActor::new(),
        (
            Duration::from_secs(3_600),
            true,
            // Use production default burst (10) so repeated re-submission would exhaust it.
            ChannelUpdateRateLimitConfig::default(),
            store.clone(),
            gossip_actor.clone(),
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            chain_client.clone(),
        ),
    )
    .await
    .expect("spawn store actor");

    let honest_peer = gen_rand_fiber_public_key();
    let now = now_timestamp_as_millis_u64();
    let cu1_n1 = ch1.create_channel_update_of_node1(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );
    let cu1_n2 = ch1.create_channel_update_of_node2(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );
    let cu2_n1 = ch2.create_channel_update_of_node1(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );
    let cu2_n2 = ch2.create_channel_update_of_node2(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );

    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            honest_peer,
            vec![
                BroadcastMessage::ChannelAnnouncement(ch1.channel_announcement.clone()),
                BroadcastMessage::ChannelUpdate(cu1_n1.clone()),
                BroadcastMessage::ChannelUpdate(cu1_n2.clone()),
                BroadcastMessage::ChannelAnnouncement(ch2.channel_announcement.clone()),
                BroadcastMessage::ChannelUpdate(cu2_n1.clone()),
                BroadcastMessage::ChannelUpdate(cu2_n2.clone()),
            ],
        ))
        .expect("send SaveMessages");
    flush_store_actor(&store_actor).await;

    // Run 12 ticks (> DEFAULT_GOSSIP_CHANNEL_UPDATE_BURST = 10) during a simulated CKB RPC outage.
    for tick in 0..12 {
        chain_client.reset_live_cell_calls();
        store_actor
            .send_message(ExtendedGossipMessageStoreMessage::Tick)
            .expect("send Tick");
        flush_store_actor(&store_actor).await;
        flush_gossip_actor(&gossip_actor).await;
        assert_eq!(
            chain_client.live_cell_calls(),
            2,
            "tick {tick}: expected exactly 1 live-cell check per deferred channel"
        );
    }
    assert_eq!(
        query_calls.load(Ordering::SeqCst),
        0,
        "spawn_query_tasks must not query peers when ChannelAnnouncement is already buffered"
    );
    assert!(
        violations.lock().expect("lock violations").is_empty(),
        "deferred ChannelAnnouncements must not exhaust ChannelUpdateLimiter or penalize peer"
    );

    // Restore CKB RPC; one maintenance tick must persist both CAs and all 4 pending CUs.
    chain_client.set_default_liveness(&op1, ScriptedCellLiveness::Live);
    chain_client.set_default_liveness(&op2, ScriptedCellLiveness::Live);
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send recovery Tick");
    flush_store_actor(&store_actor).await;
    flush_gossip_actor(&gossip_actor).await;

    assert!(store.get_latest_channel_announcement(&op1).is_some());
    assert!(store.get_latest_channel_announcement(&op2).is_some());
    assert_eq!(store.get_latest_channel_update(&op1, true), Some(cu1_n1));
    assert_eq!(store.get_latest_channel_update(&op1, false), Some(cu1_n2));
    assert_eq!(store.get_latest_channel_update(&op2, true), Some(cu2_n1));
    assert_eq!(store.get_latest_channel_update(&op2, false), Some(cu2_n2));
    assert!(violations.lock().expect("lock violations").is_empty());

    // Conversely, an orphan ChannelUpdate whose CA is genuinely missing must still trigger a query.
    let orphan_cu = ch3.create_channel_update_of_node1(
        fiber_types::ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now),
    );
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            honest_peer,
            vec![BroadcastMessage::ChannelUpdate(orphan_cu.clone())],
        ))
        .expect("send orphan CU");
    flush_store_actor(&store_actor).await;
    store_actor
        .send_message(ExtendedGossipMessageStoreMessage::Tick)
        .expect("send orphan Tick");
    crate::wait_until_async_timeout(|| async { query_calls.load(Ordering::SeqCst) == 1 }).await;
    // Allow the query task's returned SaveMessages([CA3, orphan_cu]) to reach the store actor,
    // then tick once to verify and persist both.
    crate::wait_until_async_timeout(|| async {
        store_actor
            .send_message(ExtendedGossipMessageStoreMessage::Tick)
            .expect("send persist Tick");
        flush_store_actor(&store_actor).await;
        store.get_latest_channel_update(&op3, true) == Some(orphan_cu.clone())
    })
    .await;
    assert!(store.get_latest_channel_announcement(&op3).is_some());
    assert!(violations.lock().expect("lock violations").is_empty());
}

#[tokio::test]
async fn test_active_sync_allows_many_distinct_channels_while_limiting_same_channel_flood() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};
    use crate::fiber::types::ChannelUpdateChannelFlags;
    use crate::tests::gen_utils::ChannelTestContext;

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let (gossip_actor, _gossip_handle) = Actor::spawn(None, NoopGossipActor, ())
        .await
        .expect("spawn noop gossip actor");
    let mut state = ExtendedGossipMessageStoreState::new(
        false,
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 2,
        },
        store.clone(),
        gossip_actor,
        Arc::new(AtomicU64::new(0)),
        chain_actor,
        MockCkbChainClient::new(shared_state),
    );
    state.channel_update_limiter = ChannelUpdateLimiter::with_limits(
        ChannelUpdateRateLimitConfig {
            interval_ms: 60_000,
            burst: 2,
        },
        10,
        2,
    );

    // `new_channel_update_unsigned` clears bit 0 for node1 updates, so step by 2ms to ensure
    // strictly increasing timestamps and a deterministic `expected_cursor`.
    let now = now_timestamp_as_millis_u64() & !1u64;
    let ch1 = ChannelTestContext::gen().await;
    let ch2 = ChannelTestContext::gen().await;
    let ch3 = ChannelTestContext::gen().await;
    for ch in [&ch1, &ch2, &ch3] {
        store.save_channel_announcement(now, ch.channel_announcement.clone());
    }

    let cu1 = ch1.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now + 2),
    );
    let cu2 = ch2.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now + 4),
    );
    let cu3 = ch3.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(now + 6),
    );
    let expected_cursor = cu3.cursor();
    let peer = gen_rand_fiber_public_key();

    // 3 distinct channels (> max_entries_per_peer = 2) succeed without stalling active sync.
    let res = state
        .save_active_sync_messages(
            &peer,
            vec![
                BroadcastMessage::ChannelUpdate(cu1),
                BroadcastMessage::ChannelUpdate(cu2),
                BroadcastMessage::ChannelUpdate(cu3),
            ],
        )
        .await;
    assert!(matches!(
        res,
        ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == expected_cursor
    ));
    assert_eq!(state.channel_update_limiter.tracked_keys(), 2);

    // Repeated updates for the SAME channel direction in active sync are still rate-limited
    // once burst (2) is exceeded.
    let flood1 = ch3.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        43,
        42,
        42,
        Some(now + 8),
    );
    let flood2 = ch3.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        44,
        42,
        42,
        Some(now + 10),
    );
    let res = state
        .save_active_sync_messages(
            &peer,
            vec![
                BroadcastMessage::ChannelUpdate(flood1),
                BroadcastMessage::ChannelUpdate(flood2),
            ],
        )
        .await;
    assert!(matches!(res, ActiveSyncSaveMessagesResult::Pending));
}

#[derive(Debug)]
enum PrivateBudgetSyncEvent {
    Finished(Cursor),
    Aborted,
    Violation(#[allow(dead_code)] GossipViolation),
}

struct PrivateBudgetServingGossipActor;

#[async_trait::async_trait]
impl Actor for PrivateBudgetServingGossipActor {
    type Msg = GossipActorMessage;
    type State = (
        Arc<Vec<(Cursor, BroadcastMessage)>>,
        Arc<std::sync::Mutex<Option<ActorRef<GossipSyncingActorMessage>>>>,
        Arc<std::sync::Mutex<Vec<Cursor>>>,
        tokio::sync::mpsc::UnboundedSender<PrivateBudgetSyncEvent>,
    );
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
        state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            GossipActorMessage::SendGossipMessage(GossipMessageWithTarget {
                message: GossipMessage::GetBroadcastMessages(req),
                ..
            }) => {
                state.2.lock().unwrap().push(req.after_cursor.clone());
                let page: Vec<BroadcastMessage> = state
                    .0
                    .iter()
                    .filter(|(c, _)| *c > req.after_cursor)
                    .take(req.count as usize)
                    .map(|(_, m)| m.clone())
                    .collect();
                if let Some(sync_actor) = state.1.lock().unwrap().clone() {
                    let _ = sync_actor.send_message(GossipSyncingActorMessage::ResponseReceived(
                        GetBroadcastMessagesResult {
                            id: req.id,
                            messages: page,
                        },
                    ));
                }
            }
            GossipActorMessage::ActiveSyncingFinished { cursor, .. } => {
                let _ = state.3.send(PrivateBudgetSyncEvent::Finished(cursor));
            }
            GossipActorMessage::ActiveSyncingAborted { .. } => {
                let _ = state.3.send(PrivateBudgetSyncEvent::Aborted);
            }
            GossipActorMessage::MaliciousPeerFound { violation, .. } => {
                let _ = state.3.send(PrivateBudgetSyncEvent::Violation(violation));
            }
            _ => {}
        }
        Ok(())
    }
}

#[tokio::test]
async fn test_active_sync_resumes_monotonically_across_private_budget_windows_for_6001_announcements(
) {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");

    let now = now_timestamp_as_millis_u64();
    let base_ts = now.saturating_sub(120_000);
    let mut entries: Vec<(Cursor, BroadcastMessage)> = Vec::with_capacity(6_002);
    for i in 0..6_001u64 {
        let na = signed_private_node_announcement(31, base_ts + i, 0);
        entries.push((na.cursor(), BroadcastMessage::NodeAnnouncement(na)));
    }
    let trailing_public = signed_node_announcement(99, base_ts + 7_000, 0);
    entries.push((
        trailing_public.cursor(),
        BroadcastMessage::NodeAnnouncement(trailing_public.clone()),
    ));
    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let all_msgs = Arc::new(entries);
    let sync_actor_slot = Arc::new(std::sync::Mutex::new(None));
    let seen_request_cursors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (gossip_actor, _gossip_handle) = Actor::spawn(
        None,
        PrivateBudgetServingGossipActor,
        (
            Arc::clone(&all_msgs),
            Arc::clone(&sync_actor_slot),
            Arc::clone(&seen_request_cursors),
            events_tx,
        ),
    )
    .await
    .expect("spawn serving gossip actor");

    // Choose a maintenance tick interval (2s) strictly larger than test
    // MAX_CONSECUTIVE_ACTIVE_SYNC_NO_PROGRESS * DEFERRED_SYNC_CURSOR_RETRY_DELAY (3 * 500ms = 1.5s),
    // mirroring production (20s Tick > 20 * 500ms = 10s no-progress abort threshold).
    let (store_actor, _store_handle) = Actor::spawn(
        None,
        ExtendedGossipMessageStoreActor::new(),
        (
            Duration::from_secs(2),
            false,
            ChannelUpdateRateLimitConfig::default(),
            store.clone(),
            gossip_actor.clone(),
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            MockCkbChainClient::new(shared_state),
        ),
    )
    .await
    .expect("spawn store actor");

    let ext_store = ExtendedGossipMessageStore {
        store: store.clone(),
        actor: store_actor.clone(),
    };
    let peer = gen_rand_fiber_public_key();
    let (sync_actor, _sync_handle) = Actor::spawn(
        None,
        GossipSyncingActor::<crate::store::Store>::new(),
        (
            peer,
            SessionId::from(1usize),
            1,
            gossip_actor.clone(),
            ext_store,
            Cursor::default(),
        ),
    )
    .await
    .expect("spawn syncing actor");
    *sync_actor_slot.lock().unwrap() = Some(sync_actor.clone());
    sync_actor
        .send_message(GossipSyncingActorMessage::NewGetRequest())
        .expect("kick off active sync");

    let event = tokio::time::timeout(Duration::from_secs(20), events_rx.recv())
        .await
        .expect("active sync completes within timeout")
        .expect("event channel open");
    match event {
        PrivateBudgetSyncEvent::Finished(final_cursor) => {
            assert_eq!(final_cursor, trailing_public.cursor());
        }
        other => {
            std::panic!("expected ActiveSyncingFinished without abort/violation, got {other:?}")
        }
    }
    assert!(
        store
            .get_latest_node_announcement(&trailing_public.node_id)
            .is_some(),
        "trailing public NodeAnnouncement after 6,001 private-only announcements must be synced"
    );

    let cursors = seen_request_cursors.lock().unwrap();
    assert!(
        cursors.windows(2).all(|w| w[1] >= w[0]),
        "active-sync request cursors must advance monotonically across budget resets"
    );
    assert!(
        events_rx.try_recv().is_err(),
        "no unexpected abort or violation events may be emitted"
    );
}

#[tokio::test]
async fn test_active_sync_aborts_unbounded_private_announcement_flood_after_budget_window_cap() {
    struct BudgetDeferringStoreActor {
        advance_epoch: bool,
    }

    #[async_trait::async_trait]
    impl Actor for BudgetDeferringStoreActor {
        type Msg = ExtendedGossipMessageStoreMessage;
        type State = (u64, Arc<AtomicU64>);
        type Arguments = Arc<AtomicU64>;

        async fn pre_start(
            &self,
            _myself: ActorRef<Self::Msg>,
            calls: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok((0, calls))
        }

        async fn handle(
            &self,
            _myself: ActorRef<Self::Msg>,
            message: Self::Msg,
            state: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            if let ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages(
                _peer,
                messages,
                reply,
            ) = message
            {
                state.1.fetch_add(1, Ordering::AcqRel);
                let epoch = state.0;
                if self.advance_epoch {
                    state.0 += 1;
                }
                let validated_cursor = if self.advance_epoch {
                    messages.first().map(|msg| match msg {
                        BroadcastMessage::NodeAnnouncement(na) => na.cursor(),
                        BroadcastMessage::ChannelUpdate(cu) => cu.cursor(),
                        BroadcastMessage::ChannelAnnouncement(_) => Cursor::default(),
                    })
                } else {
                    None
                };
                let _ = reply.send(ActiveSyncSaveMessagesResult::BudgetDeferred {
                    validated_cursor,
                    retry_after: Duration::from_millis(5),
                    budget_epoch: epoch,
                });
            }
            Ok(())
        }
    }

    let now = now_timestamp_as_millis_u64();
    let base_ts = now.saturating_sub(60_000);
    let mut entries: Vec<(Cursor, BroadcastMessage)> = Vec::new();
    for i in 0..20u64 {
        let na = signed_private_node_announcement(32, base_ts + i, 0);
        entries.push((na.cursor(), BroadcastMessage::NodeAnnouncement(na)));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let all_msgs = Arc::new(entries);

    // 1. Advancing across distinct budget_epochs must abort once MAX_ACTIVE_SYNC_PRIVATE_BUDGET_DEFERRALS
    //    windows are exceeded, even when each window advances the cursor.
    let (store, _dir) = crate::tests::test_utils::generate_store();
    let calls = Arc::new(AtomicU64::new(0));
    let (store_actor, _store_handle) = Actor::spawn(
        None,
        BudgetDeferringStoreActor {
            advance_epoch: true,
        },
        Arc::clone(&calls),
    )
    .await
    .expect("spawn mock budget-deferring store actor");
    let sync_actor_slot = Arc::new(std::sync::Mutex::new(None));
    let seen_request_cursors = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (events_tx, mut events_rx) = tokio::sync::mpsc::unbounded_channel();
    let (gossip_actor, _gossip_handle) = Actor::spawn(
        None,
        PrivateBudgetServingGossipActor,
        (
            Arc::clone(&all_msgs),
            Arc::clone(&sync_actor_slot),
            Arc::clone(&seen_request_cursors),
            events_tx,
        ),
    )
    .await
    .expect("spawn serving gossip actor");

    let ext_store = ExtendedGossipMessageStore {
        store: store.clone(),
        actor: store_actor,
    };
    let peer = gen_rand_fiber_public_key();
    let (sync_actor, _sync_handle) = Actor::spawn(
        None,
        GossipSyncingActor::<crate::store::Store>::new(),
        (
            peer,
            SessionId::from(1usize),
            1,
            gossip_actor,
            ext_store,
            Cursor::default(),
        ),
    )
    .await
    .expect("spawn syncing actor");
    *sync_actor_slot.lock().unwrap() = Some(sync_actor.clone());
    sync_actor
        .send_message(GossipSyncingActorMessage::NewGetRequest())
        .expect("kick off active sync");

    let event = tokio::time::timeout(Duration::from_secs(5), events_rx.recv())
        .await
        .expect("unbounded private flood aborts within timeout")
        .expect("event channel open");
    assert!(
        matches!(event, PrivateBudgetSyncEvent::Aborted),
        "exceeding MAX_ACTIVE_SYNC_PRIVATE_BUDGET_DEFERRALS must abort active sync, got {event:?}"
    );
    assert_eq!(
        calls.load(Ordering::Acquire) as usize,
        MAX_ACTIVE_SYNC_PRIVATE_BUDGET_DEFERRALS + 1,
        "actor must allow MAX_ACTIVE_SYNC_PRIVATE_BUDGET_DEFERRALS deferral windows and abort on the next"
    );

    // 2. If the budget epoch never resets, same-epoch retries are also bounded and abort cleanly.
    let same_epoch_calls = Arc::new(AtomicU64::new(0));
    let (stuck_store_actor, _stuck_store_handle) = Actor::spawn(
        None,
        BudgetDeferringStoreActor {
            advance_epoch: false,
        },
        Arc::clone(&same_epoch_calls),
    )
    .await
    .expect("spawn stuck-epoch store actor");
    let sync_actor_slot_2 = Arc::new(std::sync::Mutex::new(None));
    let seen_request_cursors_2 = Arc::new(std::sync::Mutex::new(Vec::new()));
    let (events_tx_2, mut events_rx_2) = tokio::sync::mpsc::unbounded_channel();
    let (gossip_actor_2, _gossip_handle_2) = Actor::spawn(
        None,
        PrivateBudgetServingGossipActor,
        (
            all_msgs,
            Arc::clone(&sync_actor_slot_2),
            Arc::clone(&seen_request_cursors_2),
            events_tx_2,
        ),
    )
    .await
    .expect("spawn serving gossip actor 2");

    let (sync_actor_2, _sync_handle_2) = Actor::spawn(
        None,
        GossipSyncingActor::<crate::store::Store>::new(),
        (
            peer,
            SessionId::from(2usize),
            2,
            gossip_actor_2,
            ExtendedGossipMessageStore {
                store,
                actor: stuck_store_actor,
            },
            Cursor::default(),
        ),
    )
    .await
    .expect("spawn syncing actor 2");
    *sync_actor_slot_2.lock().unwrap() = Some(sync_actor_2.clone());
    sync_actor_2
        .send_message(GossipSyncingActorMessage::NewGetRequest())
        .expect("kick off stuck-epoch active sync");

    let event_2 = tokio::time::timeout(Duration::from_secs(5), events_rx_2.recv())
        .await
        .expect("stuck budget epoch aborts within timeout")
        .expect("event channel open");
    assert!(
        matches!(event_2, PrivateBudgetSyncEvent::Aborted),
        "stuck budget epoch must abort active sync after same-epoch retry cap, got {event_2:?}"
    );
}

#[tokio::test]
async fn test_active_sync_prefers_healthy_peers_over_repeatedly_aborted_peers() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let (dummy_gossip, _dummy_handle) = Actor::spawn(None, NoopGossipActor, ())
        .await
        .expect("spawn noop gossip actor");

    let latest_remote_broadcast_timestamp = Arc::new(AtomicU64::new(0));
    let ext_store = ExtendedGossipMessageStore::new(
        Duration::from_secs(60),
        false,
        ChannelUpdateRateLimitConfig::default(),
        store,
        dummy_gossip.clone(),
        Arc::clone(&latest_remote_broadcast_timestamp),
        chain_actor,
        MockCkbChainClient::new(shared_state),
        dummy_gossip.get_cell(),
    )
    .await;

    let mut state = GossipActorState {
        store: ext_store,
        control: None,
        network_actor: None,
        peer_channel_index: PeerChannelIndex::default(),
        policy: GossipPolicyState::new(GossipPolicyConfig::default()),
        num_targeted_active_syncing_peers: 1,
        num_targeted_outbound_passive_syncing_peers: 1,
        next_request_id: 0,
        next_active_sync_id: 0,
        myself: dummy_gossip,
        delayed_outbound_messages: DelayedGossipMessageQueue::default(),
        next_delayed_flush_at_ms: None,
        query_reply_ports: HashMap::new(),
        peer_states: HashMap::new(),
        latest_remote_broadcast_timestamp,
    };

    let noisy_peer = gen_rand_fiber_public_key();
    let healthy_peer = gen_rand_fiber_public_key();
    let mut noisy_state = PeerState::new(SessionId::from(1usize), SessionType::Outbound);
    noisy_state.consecutive_active_sync_failures = 3;
    noisy_state.sync_status = PeerSyncStatus::FailedActiveSyncing(0);
    let healthy_state = PeerState::new(SessionId::from(2usize), SessionType::Outbound);

    state.peer_states.insert(noisy_peer, noisy_state);
    state.peer_states.insert(healthy_peer, healthy_state);

    let selected = state.peers_to_start_active_syncing();
    assert_eq!(
        selected,
        vec![healthy_peer],
        "healthy peer with 0 consecutive active-sync failures must be preferred over repeatedly aborted peer"
    );
}

#[tokio::test]
async fn test_active_sync_aborted_exponential_backoff_and_finished_resets_failures() {
    let mut context = SyncSelectionContext::new(1).await;
    let peer = context.connect_channel_peer(SessionType::Outbound);
    let actor = MockGossipActor::new();
    let myself = context.state.myself.clone();

    let expected_delays_ms = [
        ACTIVE_SYNC_FAILURE_RETRY_DELAY.as_millis() as u64,
        ACTIVE_SYNC_FAILURE_RETRY_DELAY
            .saturating_mul(2)
            .as_millis() as u64,
        ACTIVE_SYNC_FAILURE_RETRY_DELAY
            .saturating_mul(4)
            .as_millis() as u64,
        ACTIVE_SYNC_FAILURE_RETRY_DELAY
            .saturating_mul(8)
            .as_millis() as u64,
        MAX_ACTIVE_SYNC_FAILURE_RETRY_DELAY.as_millis() as u64,
    ];
    assert!(
        ACTIVE_SYNC_FAILURE_RETRY_DELAY.saturating_mul(16) > MAX_ACTIVE_SYNC_FAILURE_RETRY_DELAY,
        "5th abort must exercise MAX_ACTIVE_SYNC_FAILURE_RETRY_DELAY cap"
    );

    for (idx, expected_delay_ms) in expected_delays_ms.iter().copied().enumerate() {
        context.state.start_new_active_syncer(&peer).await;
        let PeerSyncStatus::ActiveGet(session) = context.sync_status(&peer) else {
            unreachable!("active syncing should have started");
        };
        let session_id = session.session_id;
        let sync_id = session.sync_id;
        let sync_actor = session.actor.clone();
        sync_actor.stop(None);
        sync_actor
            .wait(Some(Duration::from_secs(5)))
            .await
            .expect("active syncing actor should stop");

        let before_ms = now_timestamp_as_millis_u64();
        actor
            .handle(
                myself.clone(),
                GossipActorMessage::ActiveSyncingAborted {
                    peer,
                    session_id,
                    sync_id,
                },
                &mut context.state,
            )
            .await
            .expect("handle ActiveSyncingAborted");
        let after_ms = now_timestamp_as_millis_u64();

        let expected_failures = (idx + 1) as u32;
        assert_eq!(
            context.state.peer_states[&peer].consecutive_active_sync_failures,
            expected_failures
        );
        let PeerSyncStatus::FailedActiveSyncing(retry_after_ms) = context.sync_status(&peer) else {
            std::panic!(
                "expected FailedActiveSyncing after abort #{expected_failures}, got {:?}",
                context.sync_status(&peer)
            );
        };
        let min_expected = before_ms.saturating_add(expected_delay_ms);
        let max_expected = after_ms.saturating_add(expected_delay_ms);
        assert!(
            (*retry_after_ms >= min_expected) && (*retry_after_ms <= max_expected),
            "abort #{expected_failures}: retry_after_ms={retry_after_ms} outside [{min_expected}, {max_expected}] (expected delay {expected_delay_ms}ms)"
        );
    }

    // A subsequent ActiveSyncingFinished resets consecutive_active_sync_failures to 0.
    context.state.start_new_active_syncer(&peer).await;
    let PeerSyncStatus::ActiveGet(session) = context.sync_status(&peer) else {
        unreachable!("active syncing should have started");
    };
    let session_id = session.session_id;
    let sync_id = session.sync_id;
    let sync_actor = session.actor.clone();
    sync_actor.stop(None);
    sync_actor
        .wait(Some(Duration::from_secs(5)))
        .await
        .expect("active syncing actor should stop");

    let final_cursor = Cursor::new(
        now_timestamp_as_millis_u64(),
        BroadcastMessageID::NodeAnnouncement(peer),
    );
    actor
        .handle(
            myself,
            GossipActorMessage::ActiveSyncingFinished {
                peer,
                session_id,
                sync_id,
                cursor: final_cursor,
            },
            &mut context.state,
        )
        .await
        .expect("handle ActiveSyncingFinished");

    assert_eq!(
        context.state.peer_states[&peer].consecutive_active_sync_failures, 0,
        "ActiveSyncingFinished must reset consecutive_active_sync_failures"
    );
    assert!(
        matches!(
            context.sync_status(&peer),
            PeerSyncStatus::FinishedActiveSyncing(_)
        ),
        "expected FinishedActiveSyncing after completion, got {:?}",
        context.sync_status(&peer)
    );
}

#[tokio::test]
async fn test_active_sync_budget_deferred_suppresses_validated_cursor_when_prefix_skipped() {
    use crate::ckb::tests::test_utils::{MockChainActor, MockChainState, MockCkbChainClient};

    let (store, _dir) = crate::tests::test_utils::generate_store();
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let (chain_actor, _chain_handle) =
        Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("spawn mock chain actor");
    let (gossip_actor, _gossip_handle) = Actor::spawn(None, NoopGossipActor, ())
        .await
        .expect("spawn noop gossip actor");
    let (store_actor, _store_handle) = Actor::spawn(
        None,
        ExtendedGossipMessageStoreActor::new(),
        (
            Duration::from_secs(3_600),
            false,
            ChannelUpdateRateLimitConfig::default(),
            store,
            gossip_actor,
            Arc::new(AtomicU64::new(0)),
            chain_actor,
            MockCkbChainClient::new(shared_state),
        ),
    )
    .await
    .expect("spawn store actor");

    let peer = gen_rand_fiber_public_key();
    let now = now_timestamp_as_millis_u64();
    let base_ts = now.saturating_sub(60_000);

    // 1. Orphaned ChannelUpdate without its ChannelAnnouncement increments `skipped_no_deps`.
    let ch = ChannelTestContext::gen().await;
    let orphan_cu = ch.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(base_ts),
    );
    let orphan_cursor = orphan_cu.cursor();

    // 2. Subsequent valid private-only NodeAnnouncements at strictly higher cursors consume the
    // remaining per-peer verification budget and trigger PrivateAddressVerificationBudgetExceeded.
    let mut batch = Vec::with_capacity(MAX_PENDING_GOSSIP_MESSAGES_PER_PEER + 2);
    batch.push(BroadcastMessage::ChannelUpdate(orphan_cu));
    for i in 0..=MAX_PENDING_GOSSIP_MESSAGES_PER_PEER {
        let na = signed_private_node_announcement(41, base_ts + 1 + i as u64, 0);
        assert!(
            na.cursor() > orphan_cursor,
            "private announcement cursor must exceed skipped ChannelUpdate cursor"
        );
        batch.push(BroadcastMessage::NodeAnnouncement(na));
    }

    let result = ractor::call!(store_actor, |reply| {
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages(peer, batch, reply)
    })
    .expect("SaveActiveSyncMessages call succeeds");

    match result {
        ActiveSyncSaveMessagesResult::BudgetDeferred {
            validated_cursor,
            retry_after,
            ..
        } => {
            assert_eq!(
                validated_cursor, None,
                "BudgetDeferred must suppress validated_cursor when earlier messages in the batch were skipped"
            );
            assert!(
                !retry_after.is_zero(),
                "BudgetDeferred retry_after should be non-zero"
            );
        }
        other => std::panic!("expected BudgetDeferred with validated_cursor=None, got {other:?}"),
    }
}
