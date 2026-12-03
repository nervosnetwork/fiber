use std::sync::Mutex;

use ckb_types::{
    core::{Capacity, TransactionBuilder},
    packed::{CellInput, CellOutput, Script},
    prelude::{Builder, Entity, Pack, Unpack},
};
use ractor::{call, Actor, ActorProcessingErr};

use super::*;
use crate::{
    ckb::tests::test_utils::{submit_tx, MockChainActor, MockChainState, MockCkbChainClient},
    fiber::{
        gossip_policy::{ByteRateLimitConfig, GossipBanConfig},
        network::get_chain_hash,
        types::ChannelUpdateChannelFlags,
    },
    store::open_store,
    test_utils::TempDir,
    tests::gen_utils::{gen_rand_fiber_private_key, gen_rand_fiber_public_key},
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

struct RecordingGossipActor {
    violations: Arc<Mutex<Vec<(Pubkey, GossipViolation)>>>,
}

#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
impl Actor for RecordingGossipActor {
    type Msg = GossipActorMessage;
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
        if let GossipActorMessage::MaliciousPeerFound { peer, violation } = message {
            self.violations.lock().unwrap().push((peer, violation));
        }
        Ok(())
    }
}

fn build_spend_tx(out_point: OutPoint) -> ckb_types::core::TransactionView {
    TransactionBuilder::default()
        .input(CellInput::new(out_point, 0))
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::shannons(100_000_000_000).pack())
                .lock(Script::default())
                .build(),
        )
        .output_data(ckb_types::packed::Bytes::default())
        .build()
}

fn mark_outpoint_spent(shared_state: &Arc<std::sync::RwLock<MockChainState>>, out_point: OutPoint) {
    let spend_tx = build_spend_tx(out_point);
    shared_state.write().unwrap().txs.insert(
        spend_tx.hash().into(),
        GetTxResponse {
            transaction: Some(spend_tx),
            tx_status: TxStatus::Committed(1, Default::default(), 0),
        },
    );
}

#[tokio::test]
async fn test_stale_spent_channel_announcement_dropped_without_penalty() {
    let dir = TempDir::new("test-stale-spent-ca");
    let store = open_store(dir).expect("create store");
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let chain_client = MockCkbChainClient::new(shared_state.clone());

    let violations = Arc::new(Mutex::new(Vec::new()));
    let gossip_actor = Actor::spawn(
        None,
        RecordingGossipActor {
            violations: violations.clone(),
        },
        (),
    )
    .await
    .expect("start recording gossip actor")
    .0;

    let extended_store = ExtendedGossipMessageStore::new(
        Duration::from_secs(60),
        true,
        ChannelUpdateRateLimitConfig::default(),
        store.clone(),
        gossip_actor.clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor.clone(),
        chain_client.clone(),
        gossip_actor.get_cell(),
    )
    .await;

    let stale_channel = ChannelTestContext::gen().await;
    let live_channel = ChannelTestContext::gen().await;

    // Commit and then spend stale_channel's funding cell.
    submit_tx(chain_actor.clone(), stale_channel.funding_tx.clone()).await;
    mark_outpoint_spent(&shared_state, stale_channel.channel_outpoint().clone());
    assert!(
        !chain_client
            .is_live_cell(stale_channel.channel_outpoint().clone())
            .await
            .expect("is_live_cell"),
        "stale channel funding cell should be spent"
    );

    // Commit live_channel's funding cell and keep it live.
    submit_tx(chain_actor.clone(), live_channel.funding_tx.clone()).await;
    assert!(
        chain_client
            .is_live_cell(live_channel.channel_outpoint().clone())
            .await
            .expect("is_live_cell"),
        "live channel funding cell should be live"
    );

    let peer = gen_rand_fiber_public_key();
    let result = call!(
        extended_store.actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        vec![
            BroadcastMessage::ChannelAnnouncement(stale_channel.channel_announcement.clone()),
            BroadcastMessage::ChannelAnnouncement(live_channel.channel_announcement.clone()),
        ]
    )
    .expect("extended store actor alive");

    assert!(
        matches!(result, ActiveSyncSaveMessagesResult::Validated(_)),
        "active sync should advance past stale spent announcement without rejecting peer, got {:?}",
        result
    );
    assert_eq!(
        store.get_latest_channel_announcement(stale_channel.channel_outpoint()),
        None,
        "stale spent channel announcement must not be saved to store"
    );
    assert!(
        store
            .get_latest_channel_announcement(live_channel.channel_outpoint())
            .is_some(),
        "subsequent live channel announcement in the same batch must still be saved"
    );

    // Also test passive gossip path (SaveMessages -> prune_messages_to_be_saved).
    extended_store
        .actor
        .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
            peer,
            vec![BroadcastMessage::ChannelAnnouncement(
                stale_channel.channel_announcement.clone(),
            )],
        ))
        .expect("send SaveMessages");
    // Synchronize on the actor queue by issuing a follow-up call.
    let _ = call!(
        extended_store.actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        vec![]
    )
    .expect("extended store actor alive");
    tokio::time::sleep(Duration::from_millis(50)).await;

    assert_eq!(
        store.get_latest_channel_announcement(stale_channel.channel_outpoint()),
        None,
        "stale spent channel announcement must remain absent after passive gossip"
    );
    assert!(
        violations.lock().unwrap().is_empty(),
        "relaying a validly signed stale spent channel announcement must not penalize the peer: {:?}",
        violations.lock().unwrap()
    );
}

#[tokio::test]
async fn test_forged_spent_channel_announcement_still_penalized() {
    let dir = TempDir::new("test-forged-spent-ca");
    let store = open_store(dir).expect("create store");
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let chain_client = MockCkbChainClient::new(shared_state.clone());

    let violations = Arc::new(Mutex::new(Vec::new()));
    let gossip_actor = Actor::spawn(
        None,
        RecordingGossipActor {
            violations: violations.clone(),
        },
        (),
    )
    .await
    .expect("start recording gossip actor")
    .0;

    let extended_store = ExtendedGossipMessageStore::new(
        Duration::from_secs(60),
        true,
        ChannelUpdateRateLimitConfig::default(),
        store.clone(),
        gossip_actor.clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor.clone(),
        chain_client.clone(),
        gossip_actor.get_cell(),
    )
    .await;

    // Create a cell with a non-FundingLock lock script, commit it, and spend it.
    let non_funding_tx = TransactionBuilder::default()
        .output(
            CellOutput::new_builder()
                .capacity(Capacity::shannons(200_000_000_000).pack())
                .lock(Script::default())
                .build(),
        )
        .output_data(ckb_types::packed::Bytes::default())
        .build();
    let forged_outpoint = non_funding_tx.output_pts_iter().next().unwrap();
    let capacity: u64 = non_funding_tx.output(0).unwrap().capacity().unpack();

    submit_tx(chain_actor.clone(), non_funding_tx).await;
    mark_outpoint_spent(&shared_state, forged_outpoint.clone());
    assert!(
        !chain_client
            .is_live_cell(forged_outpoint.clone())
            .await
            .expect("is_live_cell"),
        "forged non-FundingLock cell should be spent"
    );

    let funding_tx_sk = gen_rand_fiber_private_key();
    let node1_sk = gen_rand_fiber_private_key();
    let node2_sk = gen_rand_fiber_private_key();
    let xonly = funding_tx_sk.x_only_pub_key();
    let mut forged_ca = ChannelAnnouncement::new_unsigned(
        &node1_sk.pubkey(),
        &node2_sk.pubkey(),
        forged_outpoint.clone(),
        get_chain_hash(),
        &xonly,
        capacity as u128,
        None,
    );
    let message = forged_ca.message_to_sign();
    forged_ca.ckb_signature = Some(funding_tx_sk.sign_schnorr(message));
    forged_ca.node1_signature = Some(node1_sk.sign(message));
    forged_ca.node2_signature = Some(node2_sk.sign(message));

    let attacker = gen_rand_fiber_public_key();
    let result = call!(
        extended_store.actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        attacker,
        vec![BroadcastMessage::ChannelAnnouncement(forged_ca)]
    )
    .expect("extended store actor alive");

    assert!(
        matches!(
            result,
            ActiveSyncSaveMessagesResult::Rejected(GossipViolation::InvalidBroadcastMessage)
        ),
        "forged announcement pointing to a spent non-FundingLock cell must be rejected, got {:?}",
        result
    );
    assert_eq!(
        store.get_latest_channel_announcement(&forged_outpoint),
        None
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        *violations.lock().unwrap(),
        vec![(attacker, GossipViolation::InvalidBroadcastMessage)],
        "attacker relaying a forged spent non-FundingLock announcement must still be penalized"
    );
}

#[tokio::test]
async fn test_active_sync_advances_past_channel_update_for_verified_spent_channel() {
    use crate::fiber::types::ChannelUpdateChannelFlags;
    use crate::now_timestamp_as_millis_u64;

    let dir = TempDir::new("test-spent-cu-active-sync");
    let store = open_store(dir).expect("create store");
    let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
    let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
        .await
        .expect("start mock chain actor")
        .0;
    let chain_client = MockCkbChainClient::new(shared_state.clone());

    let violations = Arc::new(Mutex::new(Vec::new()));
    let gossip_actor = Actor::spawn(
        None,
        RecordingGossipActor {
            violations: violations.clone(),
        },
        (),
    )
    .await
    .expect("start recording gossip actor")
    .0;

    let extended_store = ExtendedGossipMessageStore::new(
        Duration::from_secs(60),
        true,
        ChannelUpdateRateLimitConfig::default(),
        store.clone(),
        gossip_actor.clone(),
        Arc::new(AtomicU64::new(0)),
        chain_actor.clone(),
        chain_client.clone(),
        gossip_actor.get_cell(),
    )
    .await;

    let stale_channel = ChannelTestContext::gen().await;
    let channel_outpoint = stale_channel.channel_outpoint().clone();

    submit_tx(chain_actor.clone(), stale_channel.funding_tx.clone()).await;
    mark_outpoint_spent(&shared_state, channel_outpoint.clone());
    assert!(
        !chain_client
            .is_live_cell(channel_outpoint.clone())
            .await
            .expect("is_live_cell"),
        "stale channel funding cell should be spent"
    );

    let now = now_timestamp_as_millis_u64() + 1_000;
    let cu1 = stale_channel.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        144,
        0,
        0,
        Some(now),
    );
    let cu2 = stale_channel.create_channel_update_of_node2(
        ChannelUpdateChannelFlags::empty(),
        144,
        0,
        0,
        Some(now + 1),
    );

    let peer = gen_rand_fiber_public_key();

    // Batch 1: CA(spent) followed by CU1(spent) in the same batch.
    // Both should be treated as stale and cursor must advance past CU1.
    let result1 = call!(
        extended_store.actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        vec![
            BroadcastMessage::ChannelAnnouncement(stale_channel.channel_announcement.clone()),
            BroadcastMessage::ChannelUpdate(cu1.clone()),
        ]
    )
    .expect("extended store actor alive");

    assert_eq!(
        match result1 {
            ActiveSyncSaveMessagesResult::Validated(cursor) => Some(cursor),
            other => std::panic!(
                "expected Validated for spent CA + CU batch, got {:?}",
                other
            ),
        },
        Some(cu1.cursor()),
        "active sync must advance cursor past dependent ChannelUpdate of a verified spent channel"
    );

    // Batch 2: Another CU2(spent) for the same spent outpoint arrives in a subsequent batch.
    // The cached spent-outpoint decision must discard it as stale and advance the cursor.
    let result2 = call!(
        extended_store.actor,
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        vec![BroadcastMessage::ChannelUpdate(cu2.clone())]
    )
    .expect("extended store actor alive");

    assert_eq!(
        match result2 {
            ActiveSyncSaveMessagesResult::Validated(cursor) => Some(cursor),
            other => std::panic!("expected Validated for follow-up spent CU, got {:?}", other),
        },
        Some(cu2.cursor()),
        "active sync must advance cursor past follow-up ChannelUpdate of a verified spent channel"
    );

    assert_eq!(
        store.get_latest_channel_announcement(&channel_outpoint),
        None
    );
    assert_eq!(
        store.get_latest_channel_update(&channel_outpoint, true),
        None
    );
    assert_eq!(
        store.get_latest_channel_update(&channel_outpoint, false),
        None
    );

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        violations.lock().unwrap().is_empty(),
        "relaying ChannelUpdate for a verified spent channel must not penalize the peer: {:?}",
        violations.lock().unwrap()
    );
}
