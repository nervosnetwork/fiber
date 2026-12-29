use std::{collections::HashSet, sync::Arc};

use ckb_types::{
    core::{tx_pool::TxStatus, TransactionView},
    packed::{Bytes, OutPoint},
    prelude::{Builder, Entity, Unpack},
};
use molecule::prelude::Byte;
use ractor::{call, concurrency::Duration, Actor, ActorProcessingErr, ActorRef};
use tokio::sync::RwLock;

use crate::tests::test_utils::{
    establish_channel_between_nodes, ChannelParameters, NetworkNode, NetworkNodeConfigBuilder,
};
use crate::{
    ckb::tests::test_utils::{MockChainActor, MockChainState},
    fiber::types::{ChannelUpdateChannelFlags, NodeAnnouncement},
};
use crate::{
    ckb::{
        contracts::{get_script_by_contract, Contract},
        tests::test_utils::MockCkbChainClient,
    },
    fiber::{
        gossip::{GossipActorMessage, GossipConfig, GossipService},
        network::{get_chain_hash, PeerChannelIndex},
        ChannelAnnouncement,
    },
};
use crate::{
    ckb::{tests::test_utils::submit_tx, CkbChainMessage},
    fiber::{
        gossip::{
            ActiveSyncSaveMessagesResult, ExtendedGossipMessageStoreMessage, GossipMessageStore,
            GossipMessageUpdates, SubscribableGossipMessageStore,
        },
        types::{BroadcastMessage, BroadcastMessageWithTimestamp, Cursor},
    },
    gen_node_announcement_from_privkey, gen_rand_node_announcement,
    store::{open_store, Store},
};
use crate::{create_invalid_ecdsa_signature, now_timestamp_as_millis_u64, ChannelTestContext};

use crate::test_utils::{get_test_root_actor, TempDir};

struct GossipTestingContext {
    chain_actor: ActorRef<CkbChainMessage>,
    gossip_actor: ActorRef<GossipActorMessage>,
    gossip_service: GossipService<Store, MockCkbChainClient>,
}

impl GossipTestingContext {
    async fn new() -> Self {
        Self::new_with_gossip_config(GossipConfig::default()).await
    }

    async fn new_with_gossip_config(gossip_config: GossipConfig) -> Self {
        let dir = TempDir::new("test-gossip-store");
        let store = open_store(dir).expect("created store failed");
        let shared_state = Arc::new(std::sync::RwLock::new(MockChainState::new()));
        let chain_actor = Actor::spawn(None, MockChainActor::new(), (None, shared_state.clone()))
            .await
            .expect("start mock chain actor")
            .0;
        let root_actor = get_test_root_actor().await;

        let (gossip_service, gossip_protocol_handle) = GossipService::start(
            gossip_config,
            store.clone(),
            chain_actor.clone(),
            MockCkbChainClient::new(shared_state.clone()),
            None,
            PeerChannelIndex::default(),
            root_actor.get_cell(),
        )
        .await;

        Self {
            chain_actor,
            gossip_actor: gossip_protocol_handle.actor().clone(),
            gossip_service,
        }
    }
}

impl GossipTestingContext {
    fn get_chain_actor(&self) -> &ActorRef<CkbChainMessage> {
        &self.chain_actor
    }

    fn get_store_update_subscriber(&self) -> impl SubscribableGossipMessageStore {
        self.gossip_service.get_subscriber()
    }

    fn get_store(&self) -> &Store {
        self.gossip_service.get_store()
    }

    fn get_extended_actor(&self) -> &ActorRef<ExtendedGossipMessageStoreMessage> {
        self.gossip_service.get_extended_actor()
    }

    async fn subscribe(&self, cursor: Cursor) -> Arc<RwLock<Vec<BroadcastMessageWithTimestamp>>> {
        let (subscriber, messages) = Subscriber::start_actor().await;
        self.get_store_update_subscriber()
            .subscribe(cursor, subscriber, |m| Some(SubscriberMessage::Update(m)))
            .await
            .expect("subscribe to store updates");
        messages
    }

    fn save_message(&self, message: BroadcastMessage) {
        self.get_extended_actor()
            .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
                crate::gen_rand_fiber_public_key(),
                vec![message],
            ))
            .expect("send message");
    }

    fn process_remote_messages(&self, peer: crate::fiber::Pubkey, messages: Vec<BroadcastMessage>) {
        self.get_extended_actor()
            .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
                peer, messages,
            ))
            .expect("send message");
    }

    async fn submit_tx(&self, tx: TransactionView) -> TxStatus {
        submit_tx(self.get_chain_actor().clone(), tx).await
    }
}

// A subscriber which subscribes to the store updates and save all updates to a vector.
struct Subscriber {
    messages: Arc<RwLock<Vec<BroadcastMessageWithTimestamp>>>,
}

impl Subscriber {
    fn new() -> Self {
        Subscriber {
            messages: Arc::new(RwLock::new(Vec::new())),
        }
    }

    async fn start_actor() -> (
        ActorRef<SubscriberMessage>,
        Arc<RwLock<Vec<BroadcastMessageWithTimestamp>>>,
    ) {
        let subscriber = Subscriber::new();
        let messages = subscriber.messages.clone();
        let (actor, _) = Actor::spawn(None, subscriber, ())
            .await
            .expect("start subscriber");
        (actor, messages)
    }
}

enum SubscriberMessage {
    Update(GossipMessageUpdates),
}

#[async_trait::async_trait]
impl Actor for Subscriber {
    type Msg = SubscriberMessage;
    type State = ();
    type Arguments = ();

    async fn pre_start(
        &self,
        _myself: ActorRef<Self::Msg>,
        _args: Self::Arguments,
    ) -> Result<Self::State, ActorProcessingErr> {
        Ok(())
    }

    async fn post_stop(
        &self,
        _myself: ActorRef<Self::Msg>,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        Ok(())
    }

    async fn handle(
        &self,
        _myself: ActorRef<Self::Msg>,
        message: Self::Msg,
        _state: &mut Self::State,
    ) -> Result<(), ActorProcessingErr> {
        match message {
            SubscriberMessage::Update(updates) => {
                let mut messages = self.messages.write().await;
                messages.extend(updates.messages);
            }
        }
        Ok(())
    }
}

#[tokio::test]
// Not supported on wasm: requires filesystem access
async fn test_save_gossip_message() {
    let context = GossipTestingContext::new().await;
    let (_, announcement) = gen_rand_node_announcement();
    context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_node_announcement(&announcement.node_id)
        .expect("get latest node announcement");
    assert_eq!(new_announcement, announcement);
}

#[tokio::test]
async fn test_saving_unconfirmed_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_eq!(new_announcement, None);
}

#[tokio::test]
async fn test_saving_confirmed_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_ne!(new_announcement, None);
}

#[tokio::test]
// Not supported on wasm: requires filesystem access
async fn test_saving_invalid_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    let tx = channel_context.funding_tx.clone();
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let output = tx.output(0).expect("get output").clone();
    let invalid_lock = output
        .lock()
        .as_builder()
        .args(
            Bytes::new_builder()
                .set(b"wrong lock args".iter().map(|b| Byte::new(*b)).collect())
                .build(),
        )
        .build();
    let invalid_output = output.as_builder().lock(invalid_lock).build();
    let invalid_tx = tx
        .as_advanced_builder()
        .set_outputs(vec![invalid_output])
        .build();
    let status = context.submit_tx(invalid_tx).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_eq!(new_announcement, None);
}

#[tokio::test]
async fn test_reject_channel_announcement_with_outpoint_index_not_zero() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;

    let real_output = channel_context
        .funding_tx
        .output(0)
        .expect("get output")
        .clone();
    let dummy_lock = get_script_by_contract(Contract::Secp256k1Lock, b"dummy_placeholder");
    let dummy_output = real_output.clone().as_builder().lock(dummy_lock).build();

    let tx_with_output_at_index_1 = TransactionView::new_advanced_builder()
        .output(dummy_output)
        .output_data(Bytes::default())
        .output(real_output)
        .output_data(Bytes::default())
        .build();

    let outpoint_index_1 = OutPoint::new_builder()
        .tx_hash(tx_with_output_at_index_1.hash())
        .index(1u32)
        .build();
    let xonly = channel_context.funding_tx_sk.x_only_pub_key();
    let capacity: u64 = channel_context
        .funding_tx
        .output(0)
        .unwrap()
        .capacity()
        .unpack();
    let mut announcement = ChannelAnnouncement::new_unsigned(
        &channel_context.node1_sk.pubkey(),
        &channel_context.node2_sk.pubkey(),
        outpoint_index_1.clone(),
        get_chain_hash(),
        &xonly,
        capacity as u128,
        None,
    );
    let message = announcement.message_to_sign();
    announcement.ckb_signature = Some(channel_context.funding_tx_sk.sign_schnorr(message));
    announcement.node1_signature = Some(channel_context.node1_sk.sign(message));
    announcement.node2_signature = Some(channel_context.node2_sk.sign(message));

    context.save_message(BroadcastMessage::ChannelAnnouncement(announcement));
    let status = context.submit_tx(tx_with_output_at_index_1).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let saved = context
        .get_store()
        .get_latest_channel_announcement(&outpoint_index_1);
    assert!(
        saved.is_some(),
        "should accept ChannelAnnouncement when funding output matches the announced outpoint index"
    );
}

#[tokio::test]
// Not supported on wasm: requires filesystem
async fn test_saving_channel_update_after_saving_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_ne!(new_announcement, None);
    for channel_update in [
        channel_context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
        channel_context.create_channel_update_of_node2(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
    ] {
        context.save_message(BroadcastMessage::ChannelUpdate(channel_update.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for b in [true, false] {
        let channel_update = context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), b);
        assert_ne!(channel_update, None);
    }
}

#[tokio::test]
async fn test_saving_channel_update_before_saving_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;

    for channel_update in [
        channel_context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
        channel_context.create_channel_update_of_node2(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
    ] {
        context.save_message(BroadcastMessage::ChannelUpdate(channel_update.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for b in [true, false] {
        let channel_update = context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), b);
        assert_eq!(channel_update, None);
    }

    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_ne!(new_announcement, None);
    for b in [true, false] {
        let channel_update = context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), b);
        // The channel update messages are discarded because we thought they are invalid.
        assert_eq!(channel_update, None);
    }
}

#[tokio::test]
async fn test_deferred_channel_announcement_keeps_dependent_update_pending() {
    let context = GossipTestingContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let channel_context = ChannelTestContext::gen().await;
    let channel_update = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        None,
    );

    context.process_remote_messages(
        peer,
        vec![
            BroadcastMessage::ChannelAnnouncement(channel_context.channel_announcement.clone()),
            BroadcastMessage::ChannelUpdate(channel_update.clone()),
        ],
    );
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None
    );
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        None
    );

    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None,
        "deferred channel announcement should remain pending until funding tx is visible",
    );
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        Some(channel_update),
        "dependent channel update should remain pending until deferred announcement is verified",
    );
}

#[tokio::test]
async fn test_saving_invalid_channel_update() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_ne!(new_announcement, None);
    for mut channel_update in [
        channel_context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
        channel_context.create_channel_update_of_node2(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
    ] {
        channel_update.signature = Some(create_invalid_ecdsa_signature());
        context.save_message(BroadcastMessage::ChannelUpdate(channel_update.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for b in [true, false] {
        let channel_update = context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), b);
        assert_eq!(channel_update, None);
    }
}

#[tokio::test]
async fn test_saving_channel_update_independency() {
    async fn test(node1_has_invalid_signature: bool, node2_has_invalid_signature: bool) {
        let context = GossipTestingContext::new().await;
        let channel_context = ChannelTestContext::gen().await;
        context.save_message(BroadcastMessage::ChannelAnnouncement(
            channel_context.channel_announcement.clone(),
        ));
        let status = context.submit_tx(channel_context.funding_tx.clone()).await;
        assert!(matches!(status, TxStatus::Committed(..)));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let new_announcement = context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint());
        assert_ne!(new_announcement, None);
        for mut channel_update in [
            channel_context.create_channel_update_of_node1(
                ChannelUpdateChannelFlags::empty(),
                42,
                42,
                42,
                None,
            ),
            channel_context.create_channel_update_of_node2(
                ChannelUpdateChannelFlags::empty(),
                42,
                42,
                42,
                None,
            ),
        ] {
            if channel_update.is_update_of_node_1() && node1_has_invalid_signature {
                channel_update.signature = Some(create_invalid_ecdsa_signature());
            }
            if channel_update.is_update_of_node_2() && node2_has_invalid_signature {
                channel_update.signature = Some(create_invalid_ecdsa_signature());
            }
            context.save_message(BroadcastMessage::ChannelUpdate(channel_update.clone()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        for is_channel_update_of_node1 in [true, false] {
            let channel_update = context.get_store().get_latest_channel_update(
                channel_context.channel_outpoint(),
                is_channel_update_of_node1,
            );
            if is_channel_update_of_node1 {
                if node1_has_invalid_signature {
                    assert_eq!(channel_update, None);
                } else {
                    assert_ne!(channel_update, None);
                }
            } else if node2_has_invalid_signature {
                assert_eq!(channel_update, None);
            } else {
                assert_ne!(channel_update, None);
            }
        }
    }

    for node1_has_invalid_signature in [true, false] {
        for node2_has_invalid_signature in [true, false] {
            test(node1_has_invalid_signature, node2_has_invalid_signature).await;
        }
    }
}

#[tokio::test]
async fn test_active_sync_rejects_future_timestamp_without_saving() {
    let context = GossipTestingContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let (_, mut announcement) = gen_rand_node_announcement();
    announcement.timestamp = now_timestamp_as_millis_u64() + 120_000;

    let result = call!(
        context.get_extended_actor(),
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        vec![BroadcastMessage::NodeAnnouncement(announcement.clone())]
    )
    .expect("store actor alive");

    assert!(matches!(result, ActiveSyncSaveMessagesResult::Rejected(_)));
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0),
        vec![]
    );
}

// Verifies that when a ChannelUpdate arrives before its ChannelAnnouncement in the
// same active sync batch, the function continues processing the batch instead of
// breaking at the first missing dependency. This ensures the ChannelAnnouncement
// (which appears later in the batch due to timestamp ordering) gets verified and saved.
#[tokio::test]
async fn test_active_sync_continues_past_missing_dependency_and_processes_ca() {
    let context = GossipTestingContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let channel_context = ChannelTestContext::gen().await;
    context.submit_tx(channel_context.funding_tx.clone()).await;

    let channel_outpoint = channel_context.channel_outpoint().clone();

    // Create a ChannelUpdate (timestamp = now) which will sort before the
    // ChannelAnnouncement (whose timestamp comes from the on-chain block).
    let channel_update = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        144,
        0,
        0,
        Some(now_timestamp_as_millis_u64()),
    );

    // Batch with CU first, CA second (simulating the timestamp ordering issue).
    let messages = vec![
        BroadcastMessage::ChannelUpdate(channel_update.clone()),
        BroadcastMessage::ChannelAnnouncement(channel_context.channel_announcement.clone()),
    ];

    let result = call!(
        context.get_extended_actor(),
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        messages
    )
    .expect("store actor alive");

    // CU is skipped (no_deps), so we return Pending. But critically, the CA
    // (which appears after the skipped CU in the batch) was still processed.
    assert!(
        matches!(result, ActiveSyncSaveMessagesResult::Pending),
        "expected Pending because CU was skipped due to missing dependency"
    );

    // CA should have been saved to the store despite the earlier CU being skipped.
    let saved_ca = context
        .get_store()
        .get_latest_channel_announcement(&channel_outpoint);
    assert!(
        saved_ca.is_some(),
        "ChannelAnnouncement should be saved even though an earlier CU was skipped"
    );
}

// Verifies that when a ChannelUpdate has its ChannelAnnouncement already in the store
// (from a previous sync or Tick processing), the active sync processes it as a stored
// duplicate and advances the cursor successfully, returning Validated.
#[tokio::test]
async fn test_active_sync_cu_stored_duplicate_when_ca_already_saved() {
    let context = GossipTestingContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let channel_context = ChannelTestContext::gen().await;
    let channel_outpoint = channel_context.channel_outpoint().clone();

    // Save CA first via the normal SaveMessages path
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    context.submit_tx(channel_context.funding_tx.clone()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Verify CA is now in the store
    assert!(context
        .get_store()
        .get_latest_channel_announcement(&channel_outpoint)
        .is_some());

    // Now send CU via active sync
    let channel_update = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        144,
        0,
        0,
        Some(now_timestamp_as_millis_u64()),
    );

    let messages = vec![BroadcastMessage::ChannelUpdate(channel_update.clone())];

    let result = call!(
        context.get_extended_actor(),
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        messages
    )
    .expect("store actor alive");

    assert!(
        matches!(result, ActiveSyncSaveMessagesResult::Validated(_)),
        "expected Validated because CU can be verified (CA already in store)"
    );

    // CU should now be in the store
    let saved_cu = context
        .get_store()
        .get_latest_channel_update(&channel_outpoint, true);
    assert!(
        saved_cu.is_some(),
        "ChannelUpdate should be saved when its CA is already in the store"
    );
}

// Verifies that when a message is a duplicate found in the in-memory cache but not
// yet in the store, the active sync continues instead of breaking. This allows
// subsequent messages in the batch to still be processed while Tick resolves the cached message.
#[tokio::test]
async fn test_active_sync_continues_past_cached_duplicate() {
    let context = GossipTestingContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let (_, node_announcement) = gen_rand_node_announcement();

    // First call: inserts the NA into the in-memory cache and verifies it.
    // Since NodeAnnouncements don't need CKB RPC, this succeeds.
    let messages = vec![BroadcastMessage::NodeAnnouncement(
        node_announcement.clone(),
    )];

    let result = call!(
        context.get_extended_actor(),
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        messages.clone()
    )
    .expect("store actor alive");

    assert!(
        matches!(result, ActiveSyncSaveMessagesResult::Validated(_)),
        "first save should succeed"
    );

    // Second call with a batch of two NAs: the first is a cached duplicate
    // (already in cache from first call, and in store), the second is new.
    let (_, na2) = gen_rand_node_announcement();
    let batch2 = vec![
        BroadcastMessage::NodeAnnouncement(node_announcement.clone()),
        BroadcastMessage::NodeAnnouncement(na2.clone()),
    ];

    let result2 = call!(
        context.get_extended_actor(),
        ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
        peer,
        batch2
    )
    .expect("store actor alive");

    // The first NA is a stored duplicate, the second is new and verified.
    // No missing deps → Validated.
    assert!(
        matches!(result2, ActiveSyncSaveMessagesResult::Validated(_)),
        "expected Validated: first NA is stored duplicate, second is newly verified"
    );

    // Both NAs should be in the store
    assert!(context
        .get_store()
        .get_latest_node_announcement(&node_announcement.node_id)
        .is_some());
    assert!(context
        .get_store()
        .get_latest_node_announcement(&na2.node_id)
        .is_some());
}

#[tokio::test]
async fn test_channel_update_limiter_drops_excess_updates_for_same_direction() {
    let gossip_config = GossipConfig {
        policy: crate::fiber::gossip_policy::GossipPolicyConfig {
            inbound_channel_update: crate::fiber::gossip_policy::ChannelUpdateRateLimitConfig {
                interval_ms: 60_000,
                burst: 1,
            },
            ..crate::fiber::gossip_policy::GossipPolicyConfig::default()
        },
        ..GossipConfig::default()
    };
    let context = GossipTestingContext::new_with_gossip_config(gossip_config).await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let update1 = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    );
    let update2 = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        43,
        43,
        43,
        Some(2_000),
    );
    context.process_remote_messages(
        crate::gen_rand_fiber_public_key(),
        vec![
            BroadcastMessage::ChannelUpdate(update1.clone()),
            BroadcastMessage::ChannelUpdate(update2),
        ],
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        Some(update1)
    );
}

#[tokio::test]
async fn test_channel_update_limiter_does_not_block_other_direction() {
    let gossip_config = GossipConfig {
        policy: crate::fiber::gossip_policy::GossipPolicyConfig {
            inbound_channel_update: crate::fiber::gossip_policy::ChannelUpdateRateLimitConfig {
                interval_ms: 60_000,
                burst: 1,
            },
            ..crate::fiber::gossip_policy::GossipPolicyConfig::default()
        },
        ..GossipConfig::default()
    };
    let context = GossipTestingContext::new_with_gossip_config(gossip_config).await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let update_of_node1 = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(1_000),
    );
    let update_of_node2 = channel_context.create_channel_update_of_node2(
        ChannelUpdateChannelFlags::empty(),
        43,
        43,
        43,
        Some(2_000),
    );
    context.process_remote_messages(
        crate::gen_rand_fiber_public_key(),
        vec![
            BroadcastMessage::ChannelUpdate(update_of_node1.clone()),
            BroadcastMessage::ChannelUpdate(update_of_node2.clone()),
        ],
    );

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        Some(update_of_node1)
    );
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), false),
        Some(update_of_node2)
    );
}

#[tokio::test]
async fn test_channel_update_limiter_isolated_per_peer_for_same_direction() {
    let gossip_config = GossipConfig {
        policy: crate::fiber::gossip_policy::GossipPolicyConfig {
            inbound_channel_update: crate::fiber::gossip_policy::ChannelUpdateRateLimitConfig {
                interval_ms: 60_000,
                burst: 1,
            },
            ..crate::fiber::gossip_policy::GossipPolicyConfig::default()
        },
        ..GossipConfig::default()
    };
    let context = GossipTestingContext::new_with_gossip_config(gossip_config).await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut invalid = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        41,
        41,
        41,
        Some(1_000),
    );
    invalid.signature = Some(create_invalid_ecdsa_signature());
    let valid = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        42,
        42,
        42,
        Some(2_000),
    );

    context.process_remote_messages(
        crate::gen_rand_fiber_public_key(),
        vec![BroadcastMessage::ChannelUpdate(invalid)],
    );
    context.process_remote_messages(
        crate::gen_rand_fiber_public_key(),
        vec![BroadcastMessage::ChannelUpdate(valid.clone())],
    );

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        Some(valid)
    );
}

#[tokio::test]
async fn test_saving_channel_update_with_invalid_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let tx = channel_context.funding_tx.clone();
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let output = tx.output(0).expect("get output").clone();
    let invalid_lock = output
        .lock()
        .as_builder()
        .args(
            Bytes::new_builder()
                .set(b"wrong lock args".iter().map(|b| Byte::new(*b)).collect())
                .build(),
        )
        .build();
    let invalid_output = output.as_builder().lock(invalid_lock).build();
    let invalid_tx = tx
        .as_advanced_builder()
        .set_outputs(vec![invalid_output])
        .build();
    let status = context.submit_tx(invalid_tx).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let new_announcement = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint());
    assert_eq!(new_announcement, None);
    for channel_update in [
        channel_context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
        channel_context.create_channel_update_of_node2(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            None,
        ),
    ] {
        context.save_message(BroadcastMessage::ChannelUpdate(channel_update.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for b in [true, false] {
        let channel_update = context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), b);
        assert_eq!(channel_update, None);
    }
}

#[tokio::test]
async fn test_save_outdated_gossip_message() {
    let context = GossipTestingContext::new().await;
    let (sk, old_announcement) = gen_rand_node_announcement();
    // Make sure new announcement has a different timestamp
    tokio::time::sleep(Duration::from_millis(2)).await;
    let new_announcement = gen_node_announcement_from_privkey(&sk);
    context.save_message(BroadcastMessage::NodeAnnouncement(new_announcement.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let announcement_in_store = context
        .get_store()
        .get_latest_node_announcement(&new_announcement.node_id)
        .expect("get latest node announcement");
    assert_eq!(announcement_in_store, new_announcement);

    context.save_message(BroadcastMessage::NodeAnnouncement(old_announcement.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let announcement_in_store = context
        .get_store()
        .get_latest_node_announcement(&new_announcement.node_id)
        .expect("get latest node announcement");
    assert_eq!(announcement_in_store, new_announcement);
}

#[tokio::test]
async fn test_gossip_store_updates_basic_subscription() {
    let context = GossipTestingContext::new().await;
    let messages = context.subscribe(Default::default()).await;
    let (_, announcement) = gen_rand_node_announcement();
    context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let messages = messages.read().await;
    assert!(messages.len() == 1);
    assert_eq!(
        messages[0],
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement)
    );
}

#[tokio::test]
async fn test_gossip_store_updates_repeated_saving() {
    let context = GossipTestingContext::new().await;
    let messages = context.subscribe(Default::default()).await;
    let (_, announcement) = gen_rand_node_announcement();
    for _ in 0..10 {
        context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let messages = messages.read().await;
    assert_eq!(messages.len(), 1, "{messages:?}");
    assert_eq!(
        messages[0],
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement)
    );
}

#[tokio::test]
async fn test_gossip_store_updates_saving_multiple_messages() {
    let context = GossipTestingContext::new().await;
    let messages = context.subscribe(Default::default()).await;
    let announcements = (0..10)
        .map(|_| gen_rand_node_announcement().1)
        .collect::<Vec<_>>();
    for announcement in &announcements {
        context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let messages = messages.read().await;
    assert_eq!(
        messages.iter().cloned().collect::<HashSet<_>>(),
        announcements
            .into_iter()
            .map(BroadcastMessageWithTimestamp::NodeAnnouncement)
            .collect::<HashSet<_>>()
    );
}

#[tokio::test]
async fn test_gossip_store_updates_saving_outdated_message() {
    let context = GossipTestingContext::new().await;
    let messages = context.subscribe(Default::default()).await;
    let (sk, old_announcement) = gen_rand_node_announcement();
    // Make sure new announcement has a different timestamp
    tokio::time::sleep(Duration::from_millis(2)).await;
    let new_announcement = gen_node_announcement_from_privkey(&sk);
    for announcement in [&old_announcement, &new_announcement] {
        context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
    }

    tokio::time::sleep(Duration::from_millis(200)).await;
    let messages = messages.read().await;
    // The subscriber may or may not receive the old announcement, but it should always receive the
    // new announcement.
    assert_eq!(
        messages[messages.len() - 1],
        BroadcastMessageWithTimestamp::NodeAnnouncement(new_announcement)
    );
}

async fn check_two_node_announcements_with_one_invalid(
    valid_announcement: NodeAnnouncement,
    invalid_announcement: NodeAnnouncement,
) {
    // Checking both saving orders (valid first, invalid first)
    for announcements in [
        [&valid_announcement, &invalid_announcement],
        [&invalid_announcement, &valid_announcement],
    ] {
        let context = GossipTestingContext::new().await;
        let messages = context.subscribe(Default::default()).await;
        for announcement in announcements {
            context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        let messages = messages.read().await;
        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0],
            BroadcastMessageWithTimestamp::NodeAnnouncement(valid_announcement.clone())
        );
    }
}

// Old message is invalid, new message is valid
#[tokio::test]
async fn test_gossip_store_updates_saving_invalid_message_1() {
    let (sk, mut old_announcement) = gen_rand_node_announcement();
    old_announcement.signature = Some(create_invalid_ecdsa_signature());
    // Make sure new announcement has a different timestamp
    tokio::time::sleep(Duration::from_millis(2)).await;
    let new_announcement = gen_node_announcement_from_privkey(&sk);

    check_two_node_announcements_with_one_invalid(new_announcement, old_announcement).await;
}

// New message is invalid, old message is valid
#[tokio::test]
async fn test_gossip_store_updates_saving_invalid_message_2() {
    let (sk, old_announcement) = gen_rand_node_announcement();
    // Make sure new announcement has a different timestamp
    tokio::time::sleep(Duration::from_millis(2)).await;
    let mut new_announcement = gen_node_announcement_from_privkey(&sk);
    new_announcement.signature = Some(create_invalid_ecdsa_signature());

    check_two_node_announcements_with_one_invalid(old_announcement, new_announcement).await;
}

// Both messages have the same timestamp, but there is one invalid message
#[tokio::test]
async fn test_gossip_store_updates_saving_invalid_message_3() {
    let (_, old_announcement) = gen_rand_node_announcement();
    let mut new_announcement = old_announcement.clone();
    new_announcement.signature = Some(create_invalid_ecdsa_signature());

    check_two_node_announcements_with_one_invalid(old_announcement, new_announcement).await;
}

#[tokio::test]
async fn test_our_own_channel_gossip_message_propagated() {
    crate::tests::test_utils::init_tracing();
    let node_a_funding_amount = 100000000000;
    let node_b_funding_amount = 11800000000;

    let [mut node_a, mut node_b] = NetworkNode::new_n_interconnected_nodes().await;

    let (_new_channel_id, _funding_tx_hash) = establish_channel_between_nodes(
        &mut node_a,
        &mut node_b,
        ChannelParameters::new(node_a_funding_amount, node_b_funding_amount),
    )
    .await;
    tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;

    for node in [&node_a, &node_b] {
        node.with_network_graph(|graph| {
            let channels = graph.channels().collect::<Vec<_>>();
            assert_eq!(channels.len(), 1);

            let channel = channels[0].clone();
            assert!(channel.update_of_node1.is_some());
            assert!(channel.update_of_node2.is_some());

            let nodes = graph.nodes().collect::<Vec<_>>();
            assert_eq!(nodes.len(), 2);
        })
        .await;
    }
}

// Regression test: verify that gossip syncing starts immediately when a peer
// connects, without waiting for the periodic TickNetworkMaintenance interval.
// With a 1-hour maintenance interval, syncing would be severely delayed unless
// PeerConnected triggers an immediate tick (as introduced by this fix).
#[tokio::test]
async fn test_gossip_sync_starts_immediately_on_peer_connect() {
    crate::tests::test_utils::init_tracing();

    // Use a very large gossip maintenance interval to ensure sync is driven by
    // the immediate PeerConnected trigger, not the periodic tick.
    const LARGE_INTERVAL_MS: u64 = 3_600_000; // 1 hour

    // Create node A with large maintenance interval and inject a node announcement
    // before connecting node B, so B must sync it via active sync on connection.
    let mut node_a = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |c| {
                c.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
            })
            .build(),
    )
    .await;

    let (_, announcement) = gen_rand_node_announcement();
    node_a.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement.clone()),
    ]));

    // Give node A a moment to store the announcement before node B connects.
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    let mut node_b = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |c| {
                c.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
            })
            .build(),
    )
    .await;

    // Connect B to A: this should immediately trigger active sync on B.
    node_b.connect_to(&mut node_a).await;

    // Wait a short time (well under the 1-hour maintenance interval).
    // With the fix, B should have actively synced A's announcement by now.
    tokio::time::sleep(tokio::time::Duration::from_millis(2000)).await;

    let synced = node_b
        .get_store()
        .get_latest_node_announcement(&announcement.node_id);
    assert!(
        synced.is_some(),
        "node B should have synced the gossip announcement from node A immediately after connecting, \
         without waiting for the periodic maintenance interval"
    );
}

// We may need to run this test multiple times to check if the gossip messages are really propagated.
#[tokio::test]
async fn test_never_miss_any_message() {
    let (_, announcement) = gen_rand_node_announcement();
    let context = GossipTestingContext::new().await;
    let messages = context.subscribe(Default::default()).await;
    context.save_message(BroadcastMessage::NodeAnnouncement(announcement.clone()));
    tokio::time::sleep(Duration::from_secs(1)).await;
    let messages = messages.read().await;
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0],
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement)
    );
}

#[tokio::test]
async fn test_gossip_store_prune_all_messages() {
    let context = GossipTestingContext::new().await;
    let num_messages = 1000usize;
    for _i in 1..=num_messages {
        let channel_context = ChannelTestContext::gen().await;
        let status = context.submit_tx(channel_context.funding_tx.clone()).await;
        assert!(matches!(status, TxStatus::Committed(..)));
        context.save_message(BroadcastMessage::ChannelAnnouncement(
            channel_context.channel_announcement.clone(),
        ));
    }
    // Wait for the message to be saved
    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .len(),
        num_messages
    );

    context
        .gossip_actor
        .send_message(GossipActorMessage::PruneStaleGossipMessages(
            now_timestamp_as_millis_u64() + 1,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(2000)).await;
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .len(),
        0
    );
}

#[tokio::test]
async fn test_gossip_store_prune_channel_announcement() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let channel_timestamp = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint())
        .expect("channel saved")
        .0;

    context
        .gossip_actor
        .send_message(GossipActorMessage::PruneStaleGossipMessages(
            channel_timestamp - 1,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_ne!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None
    );
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .len(),
        1
    );

    context
        .gossip_actor
        .send_message(GossipActorMessage::PruneStaleGossipMessages(
            channel_timestamp + 1,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None
    );
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0),
        vec![]
    );
}

#[tokio::test]
async fn test_gossip_store_prune_channel_update() {
    let context = GossipTestingContext::new().await;
    let channel_context = ChannelTestContext::gen().await;
    context.save_message(BroadcastMessage::ChannelAnnouncement(
        channel_context.channel_announcement.clone(),
    ));
    let status = context.submit_tx(channel_context.funding_tx.clone()).await;
    assert!(matches!(status, TxStatus::Committed(..)));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let channel_announcement_timestamp = context
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint())
        .expect("channel saved")
        .0;
    // The difference between the timestamp of the channel announcement below is 4.
    // This value is used because we have a convention of using even/odd to differentiate the timestamps
    // of the channel updates from different nodes. I didn't bother to look up which one is even/odd.
    // I just use 4 to make sure they are different.
    for channel_update in [
        channel_context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(channel_announcement_timestamp + 4),
        ),
        channel_context.create_channel_update_of_node2(
            ChannelUpdateChannelFlags::empty(),
            42,
            42,
            42,
            Some(channel_announcement_timestamp + 8),
        ),
    ] {
        context.save_message(BroadcastMessage::ChannelUpdate(channel_update.clone()));
    }
    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None,
        "channel announcement should be saved"
    );

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        None,
        "channel update of node 1 should be saved"
    );

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), false),
        None,
        "channel update of node 2 should be saved"
    );
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .len(),
        3
    );

    context
        .gossip_actor
        .send_message(GossipActorMessage::PruneStaleGossipMessages(
            channel_announcement_timestamp + 2,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_ne!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None,
        "channel announcement should not be pruned if there are active channel updates"
    );

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        None,
        "channel update of node 1 should not be pruned as it is active"
    );

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), false),
        None,
        "channel update of node 2 should not be pruned as it is active"
    );
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .len(),
        3
    );

    context
        .gossip_actor
        .send_message(GossipActorMessage::PruneStaleGossipMessages(
            channel_announcement_timestamp + 6,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None,
        "channel announcement should not be pruned if there are active channel updates"
    );

    assert_ne!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        None,
        "channel update of node 1 should not be pruned as channel update of node 2 is active"
    );
    assert_ne!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), false),
        None,
        "channel update of node 2 should not be pruned as it is active"
    );
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .len(),
        3
    );

    context
        .gossip_actor
        .send_message(GossipActorMessage::PruneStaleGossipMessages(
            channel_announcement_timestamp + 10,
        ))
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;

    assert_eq!(
        context
            .get_store()
            .get_latest_channel_announcement(channel_context.channel_outpoint()),
        None,
        "channel announcement should be pruned because there is no active channel updates"
    );

    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), true),
        None,
        "channel update of node 1 should be pruned as it is outdated"
    );
    assert_eq!(
        context
            .get_store()
            .get_latest_channel_update(channel_context.channel_outpoint(), false),
        None,
        "channel update of node 2 should be pruned as it is outdated"
    );
    assert_eq!(
        context
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0),
        vec![]
    );
}

#[tokio::test]
async fn test_max_cursor_filter_stops_peer_filter_actor_and_allows_resubscribe() {
    use crate::fiber::{
        network::GossipMessageWithTarget,
        types::{BroadcastMessagesFilter, GossipMessage},
    };

    let mut node_a = NetworkNode::new().await;
    let mut node_b = NetworkNode::new().await;
    node_b.connect_to(&mut node_a).await;

    // Stop node_b's gossip actor so it does not race by sending its own
    // BroadcastMessagesFilter while we drive subscribe/unsubscribe/resubscribe on node_a.
    if let Some(b_gossip) = node_b.gossip_actor.as_ref() {
        b_gossip.stop(Some("test control".to_string()));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    let peer_b = node_b.pubkey;
    let actor_name = format!(
        "peer filter actor for peer {:?} supervised by {:?}",
        &peer_b,
        node_a.gossip_actor.as_ref().expect("gossip actor").get_id(),
    );

    // Subscribe peer_b with an initial cursor.
    node_a.send_message_to_gossip_actor(GossipActorMessage::GossipMessageReceived(
        GossipMessageWithTarget {
            target: peer_b,
            message: GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                chain_hash: get_chain_hash(),
                after_cursor: Cursor::default(),
            }),
        },
    ));

    let mut first_actor = None;
    for _ in 0..40 {
        if let Some(cell) = ractor::registry::where_is(actor_name.clone()) {
            first_actor = Some(cell);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let first_actor = first_actor.expect("peer filter actor should be spawned on subscribe");

    // Unsubscribe peer_b with Cursor::max() — must stop the actor and release its registered name.
    node_a.send_message_to_gossip_actor(GossipActorMessage::GossipMessageReceived(
        GossipMessageWithTarget {
            target: peer_b,
            message: GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                chain_hash: get_chain_hash(),
                after_cursor: Cursor::max(),
            }),
        },
    ));

    let mut stopped = false;
    for _ in 0..40 {
        if ractor::registry::where_is(actor_name.clone()).is_none() {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        stopped,
        "peer filter actor must stop and release its registered name on Cursor::max() unsubscribe"
    );

    // Resubscribe peer_b — a fresh peer filter actor should spawn cleanly.
    node_a.send_message_to_gossip_actor(GossipActorMessage::GossipMessageReceived(
        GossipMessageWithTarget {
            target: peer_b,
            message: GossipMessage::BroadcastMessagesFilter(BroadcastMessagesFilter {
                chain_hash: get_chain_hash(),
                after_cursor: Cursor::default(),
            }),
        },
    ));

    let mut second_actor = None;
    for _ in 0..40 {
        if let Some(cell) = ractor::registry::where_is(actor_name.clone()) {
            second_actor = Some(cell);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let second_actor =
        second_actor.expect("peer filter actor should be spawned cleanly on resubscribe");
    assert_ne!(
        first_actor.get_id(),
        second_actor.get_id(),
        "resubscription must spawn a new peer filter actor instance"
    );
}

#[derive(Clone, Copy)]
enum FakeCellLiveness {
    Live,
    Spent,
    RpcError,
}

#[derive(Default)]
struct FakeChainState {
    txs: std::collections::HashMap<ckb_types::H256, (TransactionView, fiber_types::Hash256)>,
    cells: std::collections::HashMap<OutPoint, FakeCellLiveness>,
}

#[derive(Clone, Default)]
struct CountingFakeChainClient {
    state: Arc<std::sync::Mutex<FakeChainState>>,
    live_cell_calls: Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingFakeChainClient {
    fn insert_channel(&self, ch: &ChannelTestContext, liveness: FakeCellLiveness) {
        let mut s = self.state.lock().unwrap();
        s.txs.insert(
            ch.funding_tx.hash().unpack(),
            (ch.funding_tx.clone(), fiber_types::Hash256::from([7u8; 32])),
        );
        s.cells.insert(ch.channel_outpoint().clone(), liveness);
    }

    fn set_liveness(&self, outpoint: &OutPoint, liveness: FakeCellLiveness) {
        self.state
            .lock()
            .unwrap()
            .cells
            .insert(outpoint.clone(), liveness);
    }

    fn reset_live_cell_calls(&self) {
        self.live_cell_calls
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    fn live_cell_calls(&self) -> usize {
        self.live_cell_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl crate::ckb::client::CkbChainClient for CountingFakeChainClient {
    async fn get_transaction(
        &self,
        hash: ckb_types::H256,
    ) -> Result<crate::ckb::GetTxResponse, anyhow::Error> {
        Ok(match self.state.lock().unwrap().txs.get(&hash).cloned() {
            Some((tx, block_hash)) => crate::ckb::GetTxResponse {
                transaction: Some(tx),
                tx_status: TxStatus::Committed(1, block_hash.into(), 0),
            },
            None => crate::ckb::GetTxResponse::default(),
        })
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
        self.live_cell_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let state = self.state.lock().unwrap();
        match state.cells.get(&out_point).copied() {
            Some(FakeCellLiveness::Live) => {
                let tx_hash = out_point.tx_hash().unpack();
                let (tx, block_hash) = state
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
            Some(FakeCellLiveness::Spent) | None => Ok(ckb_jsonrpc_types::CellWithStatus {
                cell: None,
                status: "unknown".to_owned(),
                block_hash: None,
            }),
            Some(FakeCellLiveness::RpcError) => {
                Err(anyhow::anyhow!("injected get_live_cell error"))
            }
        }
    }
}

struct FastFakeChainActor;

#[async_trait::async_trait]
impl Actor for FastFakeChainActor {
    type Msg = CkbChainMessage;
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
        if let CkbChainMessage::CreateTxTracer(tracer) = message {
            let _ = tracer
                .callback
                .send(crate::ckb::CkbTxTracingResult::unknown(tracer.tx_hash));
        }
        Ok(())
    }
}

struct FakeChainGossipContext {
    store: Store,
    chain_client: CountingFakeChainClient,
    _gossip_actor: ActorRef<GossipActorMessage>,
    gossip_service: GossipService<Store, CountingFakeChainClient>,
}

impl FakeChainGossipContext {
    async fn new() -> Self {
        Self::new_with_announce_private_addr(true).await
    }

    async fn new_with_announce_private_addr(announce_private_addr: bool) -> Self {
        let mut gossip_config = GossipConfig {
            announce_private_addr,
            gossip_store_maintenance_interval: std::time::Duration::from_secs(3_600),
            gossip_network_maintenance_interval: std::time::Duration::from_secs(3_600),
            ..GossipConfig::default()
        };
        gossip_config.policy.inbound_channel_update =
            crate::fiber::gossip_policy::ChannelUpdateRateLimitConfig {
                interval_ms: 0,
                burst: 0,
            };
        let store = open_store(TempDir::new("test-gossip-fake-chain")).unwrap();
        let chain_actor = Actor::spawn(None, FastFakeChainActor, ()).await.unwrap().0;
        let chain_client = CountingFakeChainClient::default();
        let root_actor = get_test_root_actor().await;
        let (gossip_service, handle) = GossipService::start(
            gossip_config,
            store.clone(),
            chain_actor,
            chain_client.clone(),
            None,
            PeerChannelIndex::default(),
            root_actor.get_cell(),
        )
        .await;
        Self {
            store,
            chain_client,
            _gossip_actor: handle.actor().clone(),
            gossip_service,
        }
    }

    async fn save_active_sync(
        &self,
        peer: crate::fiber::Pubkey,
        messages: Vec<BroadcastMessage>,
    ) -> ActiveSyncSaveMessagesResult {
        call!(
            self.gossip_service.get_extended_actor(),
            ExtendedGossipMessageStoreMessage::SaveActiveSyncMessages,
            peer,
            messages
        )
        .unwrap()
    }

    async fn save_passive(&self, peer: crate::fiber::Pubkey, messages: Vec<BroadcastMessage>) {
        self.gossip_service
            .get_extended_actor()
            .send_message(ExtendedGossipMessageStoreMessage::SaveMessages(
                peer, messages,
            ))
            .unwrap();
        let _ = self.save_active_sync(peer, Vec::new()).await;
    }

    /// Run a store maintenance sweep and return how many live cell lookups it made.
    async fn live_cell_calls_in_next_sweep(&self) -> usize {
        self.chain_client.reset_live_cell_calls();
        self.gossip_service
            .get_extended_actor()
            .send_message(ExtendedGossipMessageStoreMessage::Tick)
            .unwrap();
        // The store actor handles messages in order, so the sweep is done once this returns.
        let _ = self
            .save_active_sync(crate::gen_rand_fiber_public_key(), Vec::new())
            .await;
        self.chain_client.live_cell_calls()
    }
}

fn make_cu(ch: &ChannelTestContext, ts: u64) -> crate::fiber::types::ChannelUpdate {
    ch.create_channel_update_of_node1(ChannelUpdateChannelFlags::empty(), 42, 42, 42, Some(ts))
}

#[tokio::test]
async fn test_active_sync_inconclusive_lookup_keeps_cursor_pending() {
    let ctx = FakeChainGossipContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let (_, valid_na) = gen_rand_node_announcement();

    // 1. CA verification with `get_live_cell` Err stays Pending across retries (`Duplicate`).
    let ch1 = ChannelTestContext::gen().await;
    let op1 = ch1.channel_outpoint().clone();
    ctx.chain_client
        .insert_channel(&ch1, FakeCellLiveness::RpcError);
    let ca_batch = vec![
        BroadcastMessage::ChannelAnnouncement(ch1.channel_announcement.clone()),
        BroadcastMessage::NodeAnnouncement(valid_na.clone()),
    ];
    for _ in 0..2 {
        assert!(matches!(
            ctx.save_active_sync(peer, ca_batch.clone()).await,
            ActiveSyncSaveMessagesResult::Pending
        ));
    }
    ctx.chain_client.set_liveness(&op1, FakeCellLiveness::Live);
    assert!(matches!(
        ctx.save_active_sync(peer, ca_batch).await,
        ActiveSyncSaveMessagesResult::Validated(c) if c == valid_na.cursor()
    ));

    // 2. Cached spent outpoint revalidation with `get_live_cell` Err stays Pending across retries.
    let ch2 = ChannelTestContext::gen().await;
    let op2 = ch2.channel_outpoint().clone();
    ctx.chain_client
        .insert_channel(&ch2, FakeCellLiveness::Spent);
    assert!(matches!(
        ctx.save_active_sync(
            peer,
            vec![BroadcastMessage::ChannelAnnouncement(
                ch2.channel_announcement.clone(),
            )],
        )
        .await,
        ActiveSyncSaveMessagesResult::Validated(_)
    ));

    ctx.chain_client
        .set_liveness(&op2, FakeCellLiveness::RpcError);
    let cu_batch = vec![
        BroadcastMessage::ChannelUpdate(make_cu(&ch2, 1_500)),
        BroadcastMessage::NodeAnnouncement(valid_na.clone()),
    ];
    for _ in 0..2 {
        assert!(matches!(
            ctx.save_active_sync(peer, cu_batch.clone()).await,
            ActiveSyncSaveMessagesResult::Pending
        ));
    }
    ctx.chain_client.set_liveness(&op2, FakeCellLiveness::Spent);
    assert!(matches!(
        ctx.save_active_sync(peer, cu_batch).await,
        ActiveSyncSaveMessagesResult::Validated(c) if c == valid_na.cursor()
    ));
}

#[tokio::test]
async fn test_repeated_spent_outpoint_updates_share_lookup_on_both_ingress_paths() {
    let ctx = FakeChainGossipContext::new().await;
    let peer = crate::gen_rand_fiber_public_key();
    let ch = ChannelTestContext::gen().await;
    let op = ch.channel_outpoint().clone();
    ctx.chain_client
        .insert_channel(&ch, FakeCellLiveness::Spent);
    let _ = ctx
        .save_active_sync(
            peer,
            vec![BroadcastMessage::ChannelAnnouncement(
                ch.channel_announcement.clone(),
            )],
        )
        .await;

    // Unsigned updates do not trigger `get_live_cell`.
    let mut unsigned = make_cu(&ch, 2_000);
    unsigned.signature = None;
    ctx.chain_client.reset_live_cell_calls();
    ctx.save_passive(peer, vec![BroadcastMessage::ChannelUpdate(unsigned)])
        .await;
    assert_eq!(ctx.chain_client.live_cell_calls(), 0);

    // 16 signed updates for the same spent outpoint share 1 lookup per batch on both paths.
    let batch = |base: u64| -> Vec<BroadcastMessage> {
        (0..16u64)
            .map(|i| BroadcastMessage::ChannelUpdate(make_cu(&ch, base + i * 4)))
            .collect()
    };
    for (liveness, expect_validated) in [
        (FakeCellLiveness::Spent, true),
        (FakeCellLiveness::RpcError, false),
    ] {
        ctx.chain_client.set_liveness(&op, liveness);
        ctx.chain_client.reset_live_cell_calls();
        ctx.save_passive(peer, batch(10_000)).await;
        assert_eq!(ctx.chain_client.live_cell_calls(), 1);

        ctx.chain_client.reset_live_cell_calls();
        let res = ctx.save_active_sync(peer, batch(20_000)).await;
        assert_eq!(
            matches!(res, ActiveSyncSaveMessagesResult::Validated(_)),
            expect_validated
        );
        assert_eq!(ctx.chain_client.live_cell_calls(), 1);
    }
}

#[tokio::test]
async fn test_active_sync_retry_drops_settled_announcement_from_pending() {
    let ctx = FakeChainGossipContext::new().await;

    // A spent funding cell settles the announcement as stale. A funding transaction unknown to
    // the chain settles it as invalid, which must not be penalized again by the next sweep.
    let mut lookups_after_settled = Vec::new();
    for funding_tx_known in [true, false] {
        let peer = crate::gen_rand_fiber_public_key();
        let ch = ChannelTestContext::gen().await;
        let op = ch.channel_outpoint().clone();
        if funding_tx_known {
            ctx.chain_client
                .insert_channel(&ch, FakeCellLiveness::RpcError);
        } else {
            ctx.chain_client
                .set_liveness(&op, FakeCellLiveness::RpcError);
        }
        let batch = vec![BroadcastMessage::ChannelAnnouncement(
            ch.channel_announcement.clone(),
        )];

        // The lookup fails, so the announcement stays pending and the sweep retries it.
        assert!(matches!(
            ctx.save_active_sync(peer, batch.clone()).await,
            ActiveSyncSaveMessagesResult::Pending
        ));
        assert!(ctx.live_cell_calls_in_next_sweep().await > 0);

        ctx.chain_client.set_liveness(&op, FakeCellLiveness::Spent);
        let result = ctx.save_active_sync(peer, batch).await;
        if funding_tx_known {
            assert!(matches!(result, ActiveSyncSaveMessagesResult::Validated(_)));
        } else {
            assert!(matches!(result, ActiveSyncSaveMessagesResult::Rejected(_)));
        }
        lookups_after_settled.push(ctx.live_cell_calls_in_next_sweep().await);
    }
    assert_eq!(lookups_after_settled, [0, 0]);
}

#[tokio::test]
async fn test_active_sync_drops_settled_announcement_already_pending_from_another_peer() {
    let ctx = FakeChainGossipContext::new().await;
    let first_peer = crate::gen_rand_fiber_public_key();
    let second_peer = crate::gen_rand_fiber_public_key();
    let ch = ChannelTestContext::gen().await;
    let op = ch.channel_outpoint().clone();
    ctx.chain_client
        .insert_channel(&ch, FakeCellLiveness::RpcError);
    let batch = vec![BroadcastMessage::ChannelAnnouncement(
        ch.channel_announcement.clone(),
    )];
    assert!(matches!(
        ctx.save_active_sync(first_peer, batch.clone()).await,
        ActiveSyncSaveMessagesResult::Pending
    ));

    // Each peer's own pending copy is dropped once its batch settles the announcement.
    ctx.chain_client.set_liveness(&op, FakeCellLiveness::Spent);
    for peer in [second_peer, first_peer] {
        assert!(matches!(
            ctx.save_active_sync(peer, batch.clone()).await,
            ActiveSyncSaveMessagesResult::Validated(_)
        ));
    }
    assert_eq!(ctx.live_cell_calls_in_next_sweep().await, 0);
}

fn make_signed_node_announcement(
    addr: &str,
    timestamp: u64,
) -> crate::fiber::types::NodeAnnouncement {
    let sk = crate::gen_rand_fiber_private_key();
    crate::fiber::types::NodeAnnouncement::new_signed(
        fiber_types::protocol::AnnouncedNodeName::from_string("test-node").expect("valid name"),
        fiber_types::FeatureVector::default(),
        vec![addr.parse().expect("valid multiaddr")],
        &sk,
        get_chain_hash(),
        timestamp,
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    )
}

#[tokio::test]
async fn test_private_address_node_announcement_advances_cursor_without_penalizing() {
    use crate::fiber::gossip_policy::GossipViolation;

    let ctx = FakeChainGossipContext::new_with_announce_private_addr(false).await;
    let peer = crate::gen_rand_fiber_public_key();
    let now = crate::now_timestamp_as_millis_u64();

    let private_na = make_signed_node_announcement("/ip4/127.0.0.1/tcp/8228", now - 2_000);
    let public_na = make_signed_node_announcement("/ip4/1.2.3.4/tcp/8228", now - 1_000);

    // 1. A validly signed private-only NodeAnnouncement advances the active sync cursor without
    // penalizing the peer or saving the announcement to the gossip store.
    let res = ctx
        .save_active_sync(
            peer,
            vec![BroadcastMessage::NodeAnnouncement(private_na.clone())],
        )
        .await;
    assert!(matches!(
        res,
        ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == private_na.cursor()
    ));
    assert!(ctx
        .store
        .get_latest_node_announcement(&private_na.node_id)
        .is_none());

    // 2. A private-only NodeAnnouncement followed by a public NodeAnnouncement does not stall
    // the batch: the public announcement is saved and cursor advances to it.
    let private_na_2 = make_signed_node_announcement("/ip4/192.168.1.2/tcp/8228", now - 1_500);
    let res = ctx
        .save_active_sync(
            peer,
            vec![
                BroadcastMessage::NodeAnnouncement(private_na_2.clone()),
                BroadcastMessage::NodeAnnouncement(public_na.clone()),
            ],
        )
        .await;
    assert!(matches!(
        res,
        ActiveSyncSaveMessagesResult::Validated(cursor) if cursor == public_na.cursor()
    ));
    assert!(ctx
        .store
        .get_latest_node_announcement(&private_na_2.node_id)
        .is_none());
    assert_eq!(
        ctx.store.get_latest_node_announcement(&public_na.node_id),
        Some(public_na)
    );

    // 3. A forged (missing or tampered signature) private-only NodeAnnouncement is still rejected
    // as malicious so a peer cannot advance the active sync cursor with unauthenticated messages.
    let mut unsigned_private_na =
        make_signed_node_announcement("/ip4/127.0.0.1/tcp/8229", now - 500);
    unsigned_private_na.signature = None;
    let res = ctx
        .save_active_sync(
            peer,
            vec![BroadcastMessage::NodeAnnouncement(unsigned_private_na)],
        )
        .await;
    assert!(matches!(
        res,
        ActiveSyncSaveMessagesResult::Rejected(GossipViolation::InvalidBroadcastMessage)
    ));

    // A tampered `Some(EcdsaSignature)` sharing the EXACT same `(node_id, timestamp)` cursor as
    // the already-cached valid `private_na` must miss the full-payload digest cache and be rejected.
    let other_na = make_signed_node_announcement("/ip4/127.0.0.1/tcp/8230", now - 2_000);
    let mut tampered_same_cursor = private_na.clone();
    tampered_same_cursor.signature = other_na.signature;
    assert_eq!(tampered_same_cursor.cursor(), private_na.cursor());
    let res = ctx
        .save_active_sync(
            peer,
            vec![BroadcastMessage::NodeAnnouncement(tampered_same_cursor)],
        )
        .await;
    assert!(matches!(
        res,
        ActiveSyncSaveMessagesResult::Rejected(GossipViolation::InvalidBroadcastMessage)
    ));
}

#[tokio::test]
async fn test_private_address_node_announcement_does_not_ban_peer_over_active_sync() {
    crate::init_tracing();

    // Node A announces only a loopback address (announce_private_addr = true).
    // Node B uses announce_private_addr = false and connects to A.
    // B must complete active sync past A's private announcement without banning or disconnecting A.
    let node_a_config = NetworkNodeConfigBuilder::new()
        .node_name(Some("private-hub".to_string()))
        .fiber_config_updater(|config| {
            config.announce_listening_addr = Some(true);
            config.announce_private_addr = Some(true);
        })
        .build();
    let mut node_a = NetworkNode::new_with_config(node_a_config).await;

    let private_na = make_signed_node_announcement(
        "/ip4/127.0.0.1/tcp/8228",
        crate::now_timestamp_as_millis_u64() - 1_000,
    );
    node_a.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(private_na.clone()),
    ]));
    crate::wait_until_async_timeout(|| async {
        node_a
            .get_store()
            .get_latest_node_announcement(&private_na.node_id)
            .is_some()
    })
    .await;

    let node_b_config = NetworkNodeConfigBuilder::new()
        .node_name(Some("public-filter-client".to_string()))
        .fiber_config_updater(|config| {
            config.announce_listening_addr = Some(false);
            config.announce_private_addr = Some(false);
            config.announced_addrs.clear();
        })
        .build();
    let mut node_b = NetworkNode::new_with_config(node_b_config).await;

    node_b.connect_to(&mut node_a).await;

    // Active sync must finish cleanly (which proves cursor advanced past A's private announcement).
    crate::wait_until_async_timeout(|| async {
        node_b.node_info().await.synced_to_graph == Some(true)
    })
    .await;

    // The private-only announcement must not be stored in B's gossip store or graph.
    assert!(node_b
        .get_store()
        .get_latest_node_announcement(&private_na.node_id)
        .is_none());
    assert!(node_b
        .get_network_graph_node(&private_na.node_id)
        .await
        .is_none());

    // Wait past several test retry intervals (ACTIVE_SYNC_FAILURE_RETRY_DELAY is 200ms in tests)
    // and confirm B keeps A connected and accepts subsequent valid public announcements from A.
    tokio::time::sleep(Duration::from_millis(1_000)).await;
    assert_eq!(node_b.node_info().await.peers_count, 1);

    let public_na = make_signed_node_announcement(
        "/ip4/1.2.3.4/tcp/8228",
        crate::now_timestamp_as_millis_u64(),
    );
    node_a.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(public_na.clone()),
    ]));
    crate::wait_until_async_timeout(|| async {
        node_b
            .get_store()
            .get_latest_node_announcement(&public_na.node_id)
            .is_some()
    })
    .await;
}
