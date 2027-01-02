use crate::fiber::channel::{
    ChannelActorMessage, ChannelCommand, ChannelOpenRecordStore, DEFAULT_COMMITMENT_FEE_RATE,
    DEFAULT_FEE_RATE, MAX_TLC_NUMBER_IN_FLIGHT, MIN_COMMITMENT_DELAY_EPOCHS,
};
use crate::fiber::fee::{MAX_FUNDING_FEE_RATE, MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS};
use crate::fiber::network::get_chain_hash;
use crate::fiber::network::onchain_upstream_removed_reason_matches;
use crate::fiber::tests::settle_tlc_set_command_tests::create_test_channel_state_with_tlc;
use crate::tests::TestCommand;
use crate::{
    ckb::{
        tests::test_utils::{
            set_next_block_timestamp, MockChainActorMiddleware, MockChainActorState,
        },
        CkbChainMessage, CkbTxTracingResult,
    },
    fiber::{
        config::{
            DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT, DEFAULT_TLC_EXPIRY_DELTA,
            MILLI_SECONDS_PER_EPOCH,
        },
        gossip::{GossipActorMessage, GossipMessageStore},
        graph::ChannelUpdateInfo,
        network::{
            select_connect_peer_address, AcceptChannelCommand, DebugEvent, FiberMessageWithTarget,
            NetworkActorStateStore, OpenChannelCommand, PeerDisconnectReason, TestFiberMessageKind,
        },
        payment::{SendPaymentCommand, SendPaymentDataExt},
        types::{
            broadcast_message_to_gossip, AddTlc, BroadcastMessageWithTimestamp,
            BroadcastMessagesFilterResult, FiberMessage, GetBroadcastMessagesResult, GossipMessage,
            Init, OpenChannelV2, ReestablishChannelV2,
        },
        BroadcastMessage, ChannelAnnouncement, ChannelUpdateChannelFlags, Cursor, FeatureVector,
        FiberActorCommand, NetworkActorMessage, NodeAnnouncement, Privkey, Pubkey,
        PublicNetworkCommand, PublicNetworkEvent, SendPaymentData,
    },
    gen_rand_fiber_public_key, gen_rand_secp256k1_keypair_tuple, gen_rand_sha256_hash,
    invoice::{Currency, InvoiceBuilder},
    now_timestamp_as_millis_u64, ChannelTestContext, NetworkServiceEvent,
};
use crate::{
    create_invalid_ecdsa_signature, gen_rand_fiber_private_key, gen_rand_node_announcement,
    test_utils::*,
};
use anyhow::anyhow;
use ckb_hash::blake2b_256;
use ckb_types::{
    core::{tx_pool::TxStatus, EpochNumberWithFraction, TransactionView},
    packed::{CellOutput, OutPoint, ScriptBuilder},
    prelude::{Builder, Entity, Pack},
};
use fiber_types::{
    ChannelFlags, ChannelOpeningStatus, Hash256, HashAlgorithm, RemoveTlcFulfill, RemoveTlcReason,
    ShutdownInfo, TLCId,
};
use musig2::{PartialSignature, SecNonce};
use ractor::{call, Actor, ActorProcessingErr, ActorRef};
use std::{borrow::Cow, str::FromStr, time::Duration};
use tentacle::{
    multiaddr::{MultiAddr, Multiaddr, Protocol},
    secio::PeerId,
    utils::TransportType,
};

fn get_test_priv_key() -> Privkey {
    Privkey::from_slice(&[42u8; 32])
}

fn get_test_pub_key() -> Pubkey {
    get_test_priv_key().pubkey()
}

#[tokio::test]
async fn test_reject_peer_without_channel_v2_at_init() {
    let mut node = NetworkNode::new().await;
    let old_peer = NetworkNode::new().await;
    let mut features = old_peer.node_info().await.features;
    features.unset_channel_v2_optional();
    features.unset_channel_v2_required();
    old_peer.update_node_features_and_wait(features).await;
    node.connect_to_nonblocking(&old_peer).await;
    node.expect_event(|event| {
        matches!(event, NetworkServiceEvent::PeerDisConnected(key, _) if *key == old_peer.pubkey)
    }).await;
    assert!(node.store.get_channel_open_records().is_empty());
    assert!(node.node_info().await.features.requires_channel_v2());
}

#[tokio::test]
async fn test_existing_v2_channel_rejects_peer_downgrade_on_reconnect() {
    let (mut node, peer, channel_id, _) =
        NetworkNode::new_2_nodes_with_established_channel(100_000_000_000, 100_000_000_000, false)
            .await;
    let mut features = peer.node_info().await.features;
    features.unset_channel_v2_optional();
    features.unset_channel_v2_required();
    peer.update_node_features_and_wait(features).await;
    node.restart().await;
    node.connect_to_nonblocking(&peer).await;
    node.expect_event(|event| {
        matches!(event, NetworkServiceEvent::PeerDisConnected(key, _) if *key == peer.pubkey)
    }).await;
    assert_eq!(
        node.get_channel_actor_state(channel_id).channel_features,
        fiber_types::ChannelFeatures::V2
    );
}

fn get_fake_peer_id_and_address() -> (PeerId, MultiAddr) {
    let peer_id = PeerId::random();
    let mut address = MultiAddr::from_str(&format!(
        "/ip4/{}.{}.{}.{}/tcp/{}",
        rand::random::<u8>(),
        rand::random::<u8>(),
        rand::random::<u8>(),
        rand::random::<u8>(),
        rand::random::<u16>()
    ))
    .expect("valid multiaddr");
    address.push(Protocol::P2P(Cow::Owned(peer_id.clone().into_bytes())));
    (peer_id, address)
}

#[tokio::test]
async fn test_fiber_message_hold_isolates_and_releases_messages_in_fifo_order() {
    init_tracing();

    let (node_a, node_b, channel_id, _) =
        NetworkNode::new_2_nodes_with_established_channel(100_000_000_000, 100_000_000_000, true)
            .await;

    node_a
        .hold_next_fiber_messages(node_b.pubkey, channel_id, TestFiberMessageKind::AddTlc, 2)
        .await;

    node_a
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::SendFiberMessage(FiberMessageWithTarget::new(
                node_b.pubkey,
                FiberMessage::add_tlc(AddTlc {
                    channel_id: gen_rand_sha256_hash(),
                    tlc_id: 0,
                    amount: 1_000,
                    payment_hash: gen_rand_sha256_hash(),
                    expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                    hash_algorithm: HashAlgorithm::CkbHash,
                    onion_packet: None,
                }),
            )),
        ))
        .expect("node_a alive");
    assert_eq!(node_a.get_held_fiber_message_count().await, 0);

    for tlc_id in 0..2 {
        node_a
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(FiberMessageWithTarget::new(
                    node_b.pubkey,
                    FiberMessage::add_tlc(AddTlc {
                        channel_id,
                        tlc_id,
                        amount: 1_000,
                        payment_hash: gen_rand_sha256_hash(),
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        hash_algorithm: HashAlgorithm::CkbHash,
                        onion_packet: None,
                    }),
                )),
            ))
            .expect("node_a alive");
    }

    node_a.wait_for_held_fiber_messages(2).await;
    assert_eq!(node_a.get_held_fiber_message_count().await, 2);

    assert!(node_b
        .get_channel_actor_state(channel_id)
        .tlc_state
        .received_tlcs
        .tlcs
        .is_empty());

    tokio::join!(node_a.release_held_fiber_messages(), async {
        node_a
            .network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(FiberMessageWithTarget::new(
                    node_b.pubkey,
                    FiberMessage::add_tlc(AddTlc {
                        channel_id,
                        tlc_id: 2,
                        amount: 1_000,
                        payment_hash: gen_rand_sha256_hash(),
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        hash_algorithm: HashAlgorithm::CkbHash,
                        onion_packet: None,
                    }),
                )),
            ))
            .expect("node_a alive");
    });

    tokio::time::timeout(event_wait_timeout(), async {
        loop {
            if node_b
                .get_channel_actor_state(channel_id)
                .tlc_state
                .received_tlcs
                .tlcs
                .len()
                == 3
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("receiver should accept released messages before the concurrent AddTlc");

    let received_tlc_ids = node_b
        .get_channel_actor_state(channel_id)
        .tlc_state
        .received_tlcs
        .tlcs
        .iter()
        .map(|tlc| match &tlc.tlc_id {
            TLCId::Received(id) => *id,
            TLCId::Offered(id) => panic!("expected received TLC, got offered TLC {id}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(received_tlc_ids, vec![0, 1, 2]);
}

#[tokio::test]
async fn test_fiber_message_hold_release_cancels_active_hold() {
    let (node_a, node_b, channel_id, _) =
        NetworkNode::new_2_nodes_with_established_channel(100_000_000_000, 100_000_000_000, true)
            .await;

    node_a
        .hold_next_fiber_messages(node_b.pubkey, channel_id, TestFiberMessageKind::AddTlc, 2)
        .await;
    node_a
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::SendFiberMessage(FiberMessageWithTarget::new(
                node_b.pubkey,
                FiberMessage::add_tlc(AddTlc {
                    channel_id,
                    tlc_id: 0,
                    amount: 1_000,
                    payment_hash: gen_rand_sha256_hash(),
                    expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                    hash_algorithm: HashAlgorithm::CkbHash,
                    onion_packet: None,
                }),
            )),
        ))
        .expect("node_a alive");
    node_a.wait_for_held_fiber_messages(1).await;

    node_a.release_held_fiber_messages().await;

    tokio::time::timeout(event_wait_timeout(), async {
        loop {
            if node_b
                .get_channel_actor_state(channel_id)
                .tlc_state
                .received_tlcs
                .tlcs
                .len()
                == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("release should cancel the active hold before resending messages");
}

#[tokio::test]
async fn test_fiber_message_hold_release_retains_unattempted_messages_after_send_error() {
    let node = NetworkNode::new().await;
    let target = gen_rand_fiber_public_key();
    let channel_id = gen_rand_sha256_hash();
    node.hold_next_fiber_messages(target, channel_id, TestFiberMessageKind::AddTlc, 2)
        .await;

    for tlc_id in 0..2 {
        node.network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(FiberMessageWithTarget::new(
                    target,
                    FiberMessage::add_tlc(AddTlc {
                        channel_id,
                        tlc_id,
                        amount: 1_000,
                        payment_hash: gen_rand_sha256_hash(),
                        expiry: now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA,
                        hash_algorithm: HashAlgorithm::CkbHash,
                        onion_packet: None,
                    }),
                )),
            ))
            .expect("node alive");
    }
    node.wait_for_held_fiber_messages(2).await;

    let result = tokio::time::timeout(event_wait_timeout(), async {
        call!(node.network_actor, |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::Test(
                TestCommand::ReleaseHeldMessages(reply),
            ))
        })
    })
    .await
    .expect("timed out releasing held Fiber messages")
    .expect("network actor alive");
    assert!(result
        .expect_err("release to an unknown peer must fail")
        .contains("1 unattempted message remains queued"));

    let remaining = tokio::time::timeout(event_wait_timeout(), async {
        call!(node.network_actor, |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::Test(
                TestCommand::TakeHeldMessages(reply),
            ))
        })
    })
    .await
    .expect("timed out taking retained Fiber messages")
    .expect("network actor alive");
    assert_eq!(remaining.len(), 1);
    assert!(matches!(
        &remaining[0].message,
        FiberMessage::ChannelNormalOperation(crate::fiber::types::FiberChannelMessage::AddTlc(
            add
        )) if add.tlc_id == 1
    ));
}

#[tokio::test]
#[should_panic(expected = "test Fiber message hold count must be positive")]
async fn test_fiber_message_hold_rejects_zero_count() {
    let node = NetworkNode::new().await;

    node.hold_next_fiber_messages(
        node.pubkey,
        gen_rand_sha256_hash(),
        TestFiberMessageKind::AddTlc,
        0,
    )
    .await;
}

#[test]
fn onchain_upstream_removed_reason_matches_exact_reason_only() {
    let mut state = create_test_channel_state_with_tlc(
        gen_rand_sha256_hash(),
        7,
        1000,
        gen_rand_sha256_hash(),
        None,
    );
    let reason = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: gen_rand_sha256_hash(),
    });

    assert!(!onchain_upstream_removed_reason_matches(&state, 7, &reason));

    state.tlc_state.set_received_tlc_removed(7, reason.clone());
    assert!(onchain_upstream_removed_reason_matches(&state, 7, &reason));

    let different_reason = RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
        payment_preimage: gen_rand_sha256_hash(),
    });
    assert!(!onchain_upstream_removed_reason_matches(
        &state,
        7,
        &different_reason
    ));
    assert!(!onchain_upstream_removed_reason_matches(&state, 8, &reason));
}

struct DelayedRemoveTlcActor;

struct DelayedRemoveTlcState {
    entered: std::sync::Arc<tokio::sync::Notify>,
    release: std::sync::Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl Actor for DelayedRemoveTlcActor {
    type Msg = ChannelActorMessage;
    type State = DelayedRemoveTlcState;
    type Arguments = DelayedRemoveTlcState;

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
        if let ChannelActorMessage::Command(ChannelCommand::RemoveTlc(_, reply)) = message {
            state.entered.notify_one();
            state.release.notified().await;
            let _ = reply.send(Ok(()));
        }
        Ok(())
    }
}

#[tokio::test]
async fn relay_onchain_tlc_remove_does_not_block_network_actor() {
    let [node] = NetworkNode::new_n_interconnected_nodes().await;
    let forwarding_channel_id = gen_rand_sha256_hash();
    let entered = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    let (channel_actor, _) = Actor::spawn(
        None,
        DelayedRemoveTlcActor,
        DelayedRemoveTlcState {
            entered: entered.clone(),
            release: release.clone(),
        },
    )
    .await
    .expect("spawn delayed channel actor");

    call!(node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::Test(TestCommand::InstallChannelActor(
            forwarding_channel_id,
            channel_actor,
            reply,
        )))
    })
    .expect("network actor alive");

    node.network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::RelayOnChainTlcRemove {
                downstream_channel_id: gen_rand_sha256_hash(),
                downstream_tlc_id: TLCId::Offered(1),
                forwarding_channel_id,
                forwarding_tlc_id: 2,
                payment_hash: gen_rand_sha256_hash(),
                reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                    payment_preimage: gen_rand_sha256_hash(),
                }),
            },
        ))
        .expect("network actor alive");
    entered.notified().await;

    let node_info = tokio::time::timeout(Duration::from_millis(250), node.node_info()).await;
    release.notify_one();
    assert!(
        node_info.is_ok(),
        "NetworkActor must remain responsive while a ChannelActor RemoveTlc reply is pending"
    );
}

fn create_invalid_node_announcement_message() -> BroadcastMessage {
    let (_, mut announcement) = gen_rand_node_announcement();
    announcement.signature = Some(create_invalid_ecdsa_signature());
    BroadcastMessage::NodeAnnouncement(announcement)
}

async fn list_connected_peers(node: &NetworkNode) -> Vec<crate::fiber::network::PeerInfo> {
    call!(node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers((), rpc_reply))
    })
    .expect("node alive")
    .expect("list peers")
}

fn create_fake_channel_announcement_message(
    priv_key: Privkey,
    capacity: u64,
    outpoint: OutPoint,
) -> (NodeAnnouncement, NodeAnnouncement, ChannelAnnouncement) {
    let x_only_pub_key = priv_key.x_only_pub_key();
    let sk1 = Privkey::from([1u8; 32]);
    let node_announcement1 = create_node_announcement_message_with_priv_key(&sk1);
    let sk2 = Privkey::from([2u8; 32]);
    let node_announcement2 = create_node_announcement_message_with_priv_key(&sk2);

    let mut channel_announcement = ChannelAnnouncement::new_unsigned(
        &sk1.pubkey(),
        &sk2.pubkey(),
        outpoint,
        get_chain_hash(),
        &x_only_pub_key,
        capacity as u128,
        None,
    );
    let message = channel_announcement.message_to_sign();

    channel_announcement.ckb_signature = Some(priv_key.sign_schnorr(message));
    channel_announcement.node1_signature = Some(sk1.sign(message));
    channel_announcement.node2_signature = Some(sk2.sign(message));
    (node_announcement1, node_announcement2, channel_announcement)
}

fn create_node_announcement_message_with_priv_key(priv_key: &Privkey) -> NodeAnnouncement {
    create_node_announcement_message_with_priv_key_and_timestamp(
        priv_key,
        now_timestamp_as_millis_u64(),
    )
}

fn create_node_announcement_message_with_priv_key_and_timestamp(
    priv_key: &Privkey,
    timestamp: u64,
) -> NodeAnnouncement {
    let node_name = "fake node";
    let expected_peer_id =
        PeerId::from_public_key(&crate::fiber::types::pubkey_to_tentacle(priv_key.pubkey()));
    let mut address = MultiAddr::from_str("/ip4/1.1.1.1/tcp/8346").expect("valid multiaddr");
    address.push(Protocol::P2P(Cow::Owned(expected_peer_id.into_bytes())));
    let addresses = vec![address];
    NodeAnnouncement::new_signed(
        node_name.into(),
        FeatureVector::default(),
        addresses,
        priv_key,
        get_chain_hash(),
        timestamp,
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    )
}

fn create_fake_node_announcement_message() -> NodeAnnouncement {
    let priv_key = get_test_priv_key();
    create_node_announcement_message_with_priv_key(&priv_key)
}

fn build_ws_multiaddr(use_wss: bool) -> Multiaddr {
    let mut addr = Multiaddr::from_str("/dns4/example.com/tcp/443").expect("valid base multiaddr");
    addr.push(if use_wss { Protocol::Wss } else { Protocol::Ws });
    addr
}

#[test]
fn test_select_connect_peer_address_respects_explicit_transport_filter() {
    let tcp = Multiaddr::from_str("/ip4/1.1.1.1/tcp/8346").expect("valid tcp multiaddr");
    let ws = Multiaddr::from_str("/ip4/1.1.1.1/tcp/8347/ws").expect("valid ws multiaddr");
    let wss = build_ws_multiaddr(true);

    let selected = select_connect_peer_address(vec![tcp, ws.clone(), wss], Some(TransportType::Ws));

    assert_eq!(selected, Some(ws));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_select_connect_peer_address_defaults_to_tcp_on_native() {
    let tcp = Multiaddr::from_str("/ip4/1.1.1.1/tcp/8346").expect("valid tcp multiaddr");
    let ws = Multiaddr::from_str("/ip4/1.1.1.1/tcp/8347/ws").expect("valid ws multiaddr");
    let wss = build_ws_multiaddr(true);

    let selected = select_connect_peer_address(vec![tcp.clone(), ws, wss], None);

    assert_eq!(selected, Some(tcp));
}

#[cfg(target_arch = "wasm32")]
#[test]
fn test_select_connect_peer_address_defaults_to_websocket_on_wasm() {
    let tcp = Multiaddr::from_str("/ip4/1.1.1.1/tcp/8346").expect("valid tcp multiaddr");
    let ws = Multiaddr::from_str("/ip4/1.1.1.1/tcp/8347/ws").expect("valid ws multiaddr");
    let wss = build_ws_multiaddr(true);

    let selected = select_connect_peer_address(vec![tcp, ws.clone(), wss.clone()], None);

    assert!(matches!(selected, Some(addr) if addr == ws || addr == wss));
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn test_send_payment_data_trampoline_hops_validation_errors() {
    let target = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();

    let base = SendPaymentCommand {
        invoice: None,
        amount: Some(1000),
        target_pubkey: Some(target),
        allow_self_payment: false,
        payment_hash: Some(payment_hash),
        final_tlc_expiry_delta: None,
        tlc_expiry_limit: None,
        timeout: None,
        max_fee_amount: None,
        max_parts: None,
        trampoline_hops: None,
        keysend: None,
        udt_type_script: None,
        dry_run: false,
        hop_hints: None,
        custom_records: None,
        max_fee_rate: None,
    };

    // Provided but empty.
    let err = SendPaymentData::new(
        SendPaymentCommand {
            trampoline_hops: Some(vec![]),
            ..base.clone()
        },
        Currency::Fibd,
    )
    .unwrap_err();
    assert!(err.contains("trampoline_hops must be non-empty"), "{err}");

    // Too many hops.
    // MAX_TRAMPOLINE_HOPS_LIMIT is currently 5; 6 should exceed it.
    let too_many = (0..6)
        .map(|_| gen_rand_fiber_public_key())
        .collect::<Vec<_>>();
    let err = SendPaymentData::new(
        SendPaymentCommand {
            trampoline_hops: Some(too_many),
            ..base.clone()
        },
        Currency::Fibd,
    )
    .unwrap_err();
    assert!(err.contains("too many trampoline_hops"), "{err}");

    // Must not contain target.
    let err = SendPaymentData::new(
        SendPaymentCommand {
            trampoline_hops: Some(vec![target]),
            ..base.clone()
        },
        Currency::Fibd,
    )
    .unwrap_err();
    assert!(err.contains("must not contain target_pubkey"), "{err}");

    // No duplicates.
    let hop = gen_rand_fiber_public_key();
    let err = SendPaymentData::new(
        SendPaymentCommand {
            trampoline_hops: Some(vec![hop, hop]),
            ..base
        },
        Currency::Fibd,
    )
    .unwrap_err();
    assert!(err.contains("must not contain duplicates"), "{err}");
}

#[tokio::test]
async fn test_network_shutdown_marks_channels_offline_after_final_child_write() {
    use crate::fiber::channel::{ChannelActorState, ChannelActorStateStore};
    use crate::fiber::ChannelConnectivityState;
    use crate::store::Store;
    use tokio::sync::oneshot;

    struct FinalChannelWriter;
    struct FinalWriteState {
        channel: ractor::ActorCell,
        store: Store,
        snapshot: Option<ChannelActorState>,
        started: Option<oneshot::Sender<()>>,
        release: Option<oneshot::Receiver<()>>,
    }

    #[async_trait::async_trait]
    impl Actor for FinalChannelWriter {
        type Msg = ();
        type State = FinalWriteState;
        type Arguments = FinalWriteState;

        async fn pre_start(
            &self,
            _: ActorRef<Self::Msg>,
            state: Self::Arguments,
        ) -> Result<Self::State, ActorProcessingErr> {
            Ok(state)
        }

        async fn post_stop(
            &self,
            _: ActorRef<Self::Msg>,
            state: &mut Self::State,
        ) -> Result<(), ActorProcessingErr> {
            state
                .channel
                .wait(Some(Duration::from_secs(5)))
                .await
                .unwrap();
            state.started.take().unwrap().send(()).unwrap();
            state.release.take().unwrap().await.unwrap();
            state
                .store
                .insert_channel_actor_state(state.snapshot.take().unwrap());
            Ok(())
        }
    }

    let (node, _peer, id) =
        create_nodes_with_established_channel(100000000000, 11800000000, false).await;
    let mut latest = node.get_channel_actor_state(id);
    assert_eq!(latest.connectivity_state, ChannelConnectivityState::Online);
    latest.tlc_state.offered_tlcs.next_tlc_id = 1765;
    let (started_tx, started_rx) = oneshot::channel();
    let (release_tx, release_rx) = oneshot::channel();
    let (_writer, writer_task) = Actor::spawn_linked(
        None,
        FinalChannelWriter,
        FinalWriteState {
            channel: node.get_channel_actor(id).await.unwrap().get_cell(),
            store: node.store.clone(),
            snapshot: Some(latest),
            started: Some(started_tx),
            release: Some(release_rx),
        },
        node.network_actor.get_cell(),
    )
    .await
    .unwrap();
    let network = node.network_actor.clone();
    let shutdown = tokio::spawn(async move { network.stop_and_wait(None, None).await.unwrap() });
    tokio::time::timeout(Duration::from_secs(5), started_rx)
        .await
        .unwrap()
        .unwrap();
    let before_final_write = node.get_channel_actor_state(id);
    let marked_offline_early =
        before_final_write.connectivity_state == ChannelConnectivityState::Offline;
    release_tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), shutdown)
        .await
        .unwrap()
        .unwrap();
    writer_task.await.unwrap();

    assert!(
        !marked_offline_early,
        "do not race the channel's final write"
    );
    let stored = node.get_channel_actor_state(id);
    assert_eq!(stored.tlc_state.offered_tlcs.next_tlc_id, 1765);
    assert_eq!(stored.connectivity_state, ChannelConnectivityState::Offline);
    assert!(stored.reestablishing);
}

#[tokio::test]
async fn test_save_our_own_node_announcement_to_graph() {
    let mut node = NetworkNode::new().await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    node.stop().await;
    let nodes = node.get_network_graph_nodes().await;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, node.get_public_key());
}

#[tokio::test]
#[should_panic]
async fn test_set_announced_addrs_with_invalid_peer_id() {
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.announced_addrs = vec![
                    "/ip4/1.1.1.1/tcp/8346/p2p/QmaFDJb9CkMrXy7nhTWBY5y9mvuykre3EzzRsCJUAVXprZ"
                        .to_string(),
                ];
            })
            .build(),
    )
    .await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    node.stop().await;
    let nodes = node.get_network_graph_nodes().await;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, node.get_public_key());
}

#[tokio::test]
async fn test_set_announced_addrs_with_valid_peer_id() {
    let mut node = NetworkNode::new().await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    node.stop().await;

    let tentacle_pubkey = crate::fiber::types::pubkey_to_tentacle(node.pubkey);
    let peer_id = PeerId::from_public_key(&tentacle_pubkey);
    let addr = format!("/ip4/1.1.1.1/tcp/8346/p2p/{}", peer_id);
    let multiaddr = Multiaddr::from_str(&addr).expect("valid multiaddr");
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .base_dir(node.base_dir.clone())
            .fiber_config_updater(move |config| {
                config.announced_addrs = vec![addr.clone()];
            })
            .build(),
    )
    .await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    node.stop().await;
    let nodes = node.get_network_graph_nodes().await;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, node.get_public_key());
    assert_eq!(
        nodes[0].addresses.iter().find(|x| *x == &multiaddr),
        Some(&multiaddr)
    );
}

#[tokio::test]
async fn test_set_announced_addrs_without_p2p() {
    let addr = "/ip4/1.1.1.1/tcp/8346".to_string();
    let cloned_addr = addr.clone();
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |config| {
                config.announced_addrs = vec![cloned_addr];
            })
            .build(),
    )
    .await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    node.stop().await;
    let tentacle_pubkey = crate::fiber::types::pubkey_to_tentacle(node.pubkey);
    let peer_id = PeerId::from_public_key(&tentacle_pubkey);
    let peer_id_bytes = peer_id.clone().into_bytes();
    let multiaddr =
        Multiaddr::from_str(&format!("{}/p2p/{}", addr, peer_id)).expect("valid multiaddr");
    let nodes = node.get_network_graph_nodes().await;
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0].node_id, node.get_public_key());
    assert!(nodes[0].addresses.clone().iter_mut().all(|multiaddr| {
        match multiaddr.pop() {
            Some(Protocol::P2P(peer_id)) => peer_id.as_ref() == peer_id_bytes.as_slice(),
            _ => false,
        }
    }));
    assert_eq!(
        nodes[0].addresses.iter().find(|x| *x == &multiaddr),
        Some(&multiaddr)
    );
}

#[tokio::test]
async fn test_sync_channel_announcement_on_startup() {
    init_tracing();

    let mut node1 = NetworkNode::new_with_node_name("node1").await;
    let mut node2 = NetworkNode::new_with_node_name("node2").await;

    let capacity = 42;
    let priv_key: Privkey = get_test_priv_key();
    let pubkey = priv_key.x_only_pub_key().serialize();
    let pubkey_hash = &blake2b_256(pubkey.as_slice())[0..20];
    let tx = TransactionView::new_advanced_builder()
        .output(
            CellOutput::new_builder()
                .capacity(capacity)
                .lock(crate::ckb::contracts::get_script_by_contract(
                    crate::ckb::contracts::Contract::FundingLock,
                    pubkey_hash,
                ))
                .build(),
        )
        .output_data([0u8; 8].pack())
        .build();
    let outpoint = tx.output_pts()[0].clone();
    let (node_announcement_1, node_announcement_2, channel_announcement) =
        create_fake_channel_announcement_message(priv_key, capacity, outpoint);

    assert!(matches!(
        node1.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    for message in [
        BroadcastMessage::NodeAnnouncement(node_announcement_1.clone()),
        BroadcastMessage::NodeAnnouncement(node_announcement_2.clone()),
        BroadcastMessage::ChannelAnnouncement(channel_announcement.clone()),
    ] {
        node1.mock_received_gossip_message_from_peer(
            get_test_pub_key(),
            broadcast_message_to_gossip(&message),
        );
    }

    node1.connect_to(&mut node2).await;

    assert!(matches!(
        node2.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let channels = node2.get_network_graph_channels().await;
    assert!(!channels.is_empty());
}

#[tokio::test]
async fn test_sync_historical_channel_announcement_on_startup_with_auto_announce_enabled() {
    init_tracing();

    let mut node1 = NetworkNode::new_with_node_name("node1").await;
    let mut node2 = NetworkNode::new_with_node_name("node2").await;

    let historical_timestamp =
        now_timestamp_as_millis_u64() - Duration::from_secs(3 * 60 * 60).as_millis() as u64;
    let capacity = 42;
    let priv_key: Privkey = get_test_priv_key();
    let pubkey = priv_key.x_only_pub_key().serialize();
    let pubkey_hash = &blake2b_256(pubkey.as_slice())[0..20];
    let tx = TransactionView::new_advanced_builder()
        .output(
            CellOutput::new_builder()
                .capacity(capacity)
                .lock(crate::ckb::contracts::get_script_by_contract(
                    crate::ckb::contracts::Contract::FundingLock,
                    pubkey_hash,
                ))
                .build(),
        )
        .output_data([0u8; 8].pack())
        .build();
    let outpoint = tx.output_pts()[0].clone();
    let (node_announcement_1, node_announcement_2, channel_announcement) =
        create_fake_channel_announcement_message(priv_key, capacity, outpoint.clone());

    set_next_block_timestamp(historical_timestamp).await;
    assert!(matches!(
        node1.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    for message in [
        BroadcastMessage::NodeAnnouncement(node_announcement_1.clone()),
        BroadcastMessage::NodeAnnouncement(node_announcement_2.clone()),
        BroadcastMessage::ChannelAnnouncement(channel_announcement.clone()),
    ] {
        node1.mock_received_gossip_message_from_peer(
            get_test_pub_key(),
            broadcast_message_to_gossip(&message),
        );
    }

    wait_until_async_timeout(|| async { !node1.get_network_graph_channels().await.is_empty() })
        .await;

    node1.connect_to(&mut node2).await;
    assert!(matches!(
        node2.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    wait_until_async_timeout(|| async { !node2.get_network_graph_channels().await.is_empty() })
        .await;

    let channels = node2.get_network_graph_channels().await;
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].channel_outpoint, outpoint);
}

#[tokio::test]
async fn test_sync_historical_channel_announcement_on_startup_with_auto_announce_disabled() {
    init_tracing();

    let mut node1 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node1".to_string()))
            .fiber_config_updater(|config| {
                config.auto_announce_node = Some(false);
            })
            .build(),
    )
    .await;
    let mut node2 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node2".to_string()))
            .fiber_config_updater(|config| {
                config.auto_announce_node = Some(false);
            })
            .build(),
    )
    .await;

    let historical_timestamp =
        now_timestamp_as_millis_u64() - Duration::from_secs(3 * 60 * 60).as_millis() as u64;
    let capacity = 42;
    let priv_key: Privkey = get_test_priv_key();
    let pubkey = priv_key.x_only_pub_key().serialize();
    let pubkey_hash = &blake2b_256(pubkey.as_slice())[0..20];
    let tx = TransactionView::new_advanced_builder()
        .output(
            CellOutput::new_builder()
                .capacity(capacity)
                .lock(crate::ckb::contracts::get_script_by_contract(
                    crate::ckb::contracts::Contract::FundingLock,
                    pubkey_hash,
                ))
                .build(),
        )
        .output_data([0u8; 8].pack())
        .build();
    let outpoint = tx.output_pts()[0].clone();
    let (node_announcement_1, node_announcement_2, channel_announcement) =
        create_fake_channel_announcement_message(priv_key, capacity, outpoint.clone());

    set_next_block_timestamp(historical_timestamp).await;
    assert!(matches!(
        node1.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    for message in [
        BroadcastMessage::NodeAnnouncement(node_announcement_1.clone()),
        BroadcastMessage::NodeAnnouncement(node_announcement_2.clone()),
        BroadcastMessage::ChannelAnnouncement(channel_announcement.clone()),
    ] {
        node1.mock_received_gossip_message_from_peer(
            get_test_pub_key(),
            broadcast_message_to_gossip(&message),
        );
    }

    wait_until_async_timeout(|| async { !node1.get_network_graph_channels().await.is_empty() })
        .await;

    assert!(matches!(
        node2.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    node1.connect_to(&mut node2).await;

    wait_until_async_timeout(|| async {
        node2.get_network_graph_channel(&outpoint).await.is_some()
    })
    .await;

    let channels = node2.get_network_graph_channels().await;
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].channel_outpoint, outpoint);
}

#[tokio::test]
async fn test_sync_historical_channel_announcement_after_restart_with_polluted_local_cursor() {
    init_tracing();

    let mut node1 = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("node1".to_string()))
            .fiber_config_updater(|config| {
                config.auto_announce_node = Some(false);
            })
            .build(),
    )
    .await;
    let mut node2 = NetworkNode::new_with_node_name("node2").await;

    node2.connect_to(&mut node1).await;
    wait_until_async_timeout(|| async {
        node2.store.get_latest_broadcast_message_cursor().is_some()
    })
    .await;
    node2.stop().await;

    let historical_timestamp =
        now_timestamp_as_millis_u64() - Duration::from_secs(3 * 60 * 60).as_millis() as u64;
    let capacity = 42;
    let priv_key: Privkey = get_test_priv_key();
    let pubkey = priv_key.x_only_pub_key().serialize();
    let pubkey_hash = &blake2b_256(pubkey.as_slice())[0..20];
    let tx = TransactionView::new_advanced_builder()
        .output(
            CellOutput::new_builder()
                .capacity(capacity)
                .lock(crate::ckb::contracts::get_script_by_contract(
                    crate::ckb::contracts::Contract::FundingLock,
                    pubkey_hash,
                ))
                .build(),
        )
        .output_data([0u8; 8].pack())
        .build();
    let outpoint = tx.output_pts()[0].clone();
    let (node_announcement_1, node_announcement_2, channel_announcement) =
        create_fake_channel_announcement_message(priv_key, capacity, outpoint.clone());

    set_next_block_timestamp(historical_timestamp).await;
    assert!(matches!(
        node1.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));

    for message in [
        BroadcastMessage::NodeAnnouncement(node_announcement_1.clone()),
        BroadcastMessage::NodeAnnouncement(node_announcement_2.clone()),
        BroadcastMessage::ChannelAnnouncement(channel_announcement.clone()),
    ] {
        node1.mock_received_gossip_message_from_peer(
            get_test_pub_key(),
            broadcast_message_to_gossip(&message),
        );
    }

    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    node2.start().await;
    assert!(matches!(
        node2.submit_tx(tx.clone()).await,
        TxStatus::Committed(..)
    ));
    node2.connect_to(&mut node1).await;

    wait_until_async_timeout(|| async { !node2.get_network_graph_channels().await.is_empty() })
        .await;

    let channels = node2.get_network_graph_channels().await;
    assert_eq!(channels.len(), 1);
    assert_eq!(channels[0].channel_outpoint, outpoint);
}

#[tokio::test]
async fn test_node1_node2_channel_update() {
    let channel_context = ChannelTestContext::gen().await;
    let funding_tx = channel_context.funding_tx.clone();
    let out_point = channel_context.channel_outpoint().clone();
    let channel_announcement = channel_context.channel_announcement.clone();
    let node = NetworkNode::new().await;
    node.submit_tx(funding_tx).await;
    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelAnnouncement(channel_announcement)),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    let channel_update_of_node1 = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        1,
        1,
        1,
        None,
    );
    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(
            channel_update_of_node1.clone(),
        )),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    let new_channel_info = node.get_network_graph_channel(&out_point).await.unwrap();
    assert_eq!(
        new_channel_info.update_of_node1,
        Some(ChannelUpdateInfo::from(&channel_update_of_node1))
    );

    let channel_update_of_node2 = channel_context.create_channel_update_of_node2(
        ChannelUpdateChannelFlags::empty(),
        2,
        2,
        2,
        None,
    );
    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(
            channel_update_of_node2.clone(),
        )),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    let new_channel_info = node.get_network_graph_channel(&out_point).await.unwrap();
    assert_eq!(
        new_channel_info.update_of_node1,
        Some(ChannelUpdateInfo::from(&channel_update_of_node1))
    );
    assert_eq!(
        new_channel_info.update_of_node2,
        Some(ChannelUpdateInfo::from(&channel_update_of_node2))
    );
}

#[tokio::test]
async fn test_channel_update_version() {
    let channel_context = ChannelTestContext::gen().await;
    let funding_tx = channel_context.funding_tx.clone();
    let out_point = channel_context.channel_outpoint().clone();
    let node = NetworkNode::new().await;
    node.submit_tx(funding_tx).await;
    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelAnnouncement(
            channel_context.channel_announcement.clone(),
        )),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    let mut channel_updates = vec![];
    for i in 0u8..3 {
        // Make sure the timestamp is different.
        tokio::time::sleep(tokio::time::Duration::from_millis(3)).await;
        channel_updates.push(channel_context.create_channel_update_of_node1(
            ChannelUpdateChannelFlags::empty(),
            i.into(),
            i.into(),
            i.into(),
            None,
        ))
    }
    let [channel_update_1, channel_update_2, channel_update_3] =
        channel_updates.try_into().expect("3 channel updates");

    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(channel_update_2.clone())),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let new_channel_info = node.get_network_graph_channel(&out_point).await.unwrap();
    assert_eq!(
        new_channel_info.update_of_node1,
        Some(ChannelUpdateInfo::from(&channel_update_2))
    );

    // Old channel update will not replace the new one.
    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(channel_update_1.clone())),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let new_channel_info = node.get_network_graph_channel(&out_point).await.unwrap();
    assert_eq!(
        new_channel_info.update_of_node1,
        Some(ChannelUpdateInfo::from(&channel_update_2))
    );

    // New channel update will replace the old one.
    node.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(channel_update_3.clone())),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let new_channel_info = node.get_network_graph_channel(&out_point).await.unwrap();
    assert_eq!(
        new_channel_info.update_of_node1,
        Some(ChannelUpdateInfo::from(&channel_update_3))
    );
}

#[tokio::test]
async fn test_query_missing_broadcast_message() {
    let channel_context = ChannelTestContext::gen().await;
    let funding_tx = channel_context.funding_tx.clone();
    let out_point = channel_context.channel_outpoint().clone();
    let channel_announcement = channel_context.channel_announcement.clone();
    // A timestamp in the recent past. It needs to be recent enough to pass the
    // broadcast subscription filter (which is latest_cursor - MAX_MISSING_BROADCAST_MESSAGE_TIMESTAMP_DRIFT,
    // i.e. ~2 hours), but old enough to be distinct from the current timestamp.
    // Node2 won't sync this during active syncing because it hasn't submitted the funding tx yet,
    // not because of the timestamp.
    let not_long_ago = now_timestamp_as_millis_u64() - 60 * 60 * 1000;

    let mut node1 = NetworkNode::new().await;
    // Set a small timestamp for the ChannelAnnouncement.
    // So that node2 will not sync this ChannelAnnouncement with node1.
    set_next_block_timestamp(not_long_ago).await;
    node1.submit_tx(funding_tx.clone()).await;
    node1.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelAnnouncement(channel_announcement)),
    );
    let channel_update = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        1,
        1,
        1,
        Some(not_long_ago + 10),
    );
    node1.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(channel_update.clone())),
    );
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let node1_channel_info = node1.get_network_graph_channel(&out_point).await.unwrap();
    assert_ne!(node1_channel_info.update_of_node1, None);

    let mut node2 = NetworkNode::new().await;
    node1.connect_to(&mut node2).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    // Verify that node2 still does not have channel info after active syncing done.
    let node2_channel_info = node2.get_network_graph_channel(&out_point).await;
    assert_eq!(node2_channel_info, None);

    node1
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::BroadcastMessages(vec![
                BroadcastMessageWithTimestamp::ChannelUpdate(channel_update.clone()),
            ]),
        ))
        .expect("send message to network actor");
    node2.submit_tx(funding_tx.clone()).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let node2_channel_info = node2.get_network_graph_channel(&out_point).await.unwrap();
    assert_eq!(node1_channel_info, node2_channel_info);
}

#[tokio::test]
async fn test_prune_channel_announcement_and_receive_channel_update() {
    let channel_context = ChannelTestContext::gen().await;
    let funding_tx = channel_context.funding_tx.clone();
    let out_point = channel_context.channel_outpoint().clone();
    let channel_announcement = channel_context.channel_announcement.clone();
    let [node1, node2] = NetworkNode::new_n_interconnected_nodes().await;
    let update_of_node1 = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        1,
        1,
        1,
        None,
    );
    node1.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
            messages: vec![
                BroadcastMessage::ChannelAnnouncement(channel_announcement.clone()),
                BroadcastMessage::ChannelUpdate(update_of_node1.clone()),
            ],
        }),
    );
    node1.submit_tx(funding_tx.clone()).await;
    node2.submit_tx(funding_tx.clone()).await;

    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    assert_ne!(node1.get_network_graph_channel(&out_point).await, None);
    assert_ne!(node2.get_network_graph_channel(&out_point).await, None);

    // Prune the channel messages from node2.
    node2.send_message_to_gossip_actor(GossipActorMessage::PruneStaleGossipMessages(
        now_timestamp_as_millis_u64() + 1,
    ));

    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    // Even though node2 has pruned the channel messages from store, it still have
    // the channel information in the network graph. This information is only expected
    // to be removed after a restart.
    assert_ne!(node2.get_network_graph_channel(&out_point).await, None);
    assert_eq!(
        node2
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .into_iter()
            .filter(|message| !matches!(
                message,
                BroadcastMessageWithTimestamp::NodeAnnouncement(_)
            ))
            .collect::<Vec<_>>(),
        vec![]
    );

    let update_of_node2 = channel_context.create_channel_update_of_node2(
        ChannelUpdateChannelFlags::empty(),
        2,
        2,
        2,
        None,
    );
    // Node1 should still have the channel info.
    node1.mock_received_gossip_message_from_peer(
        get_test_pub_key(),
        broadcast_message_to_gossip(&BroadcastMessage::ChannelUpdate(update_of_node2.clone())),
    );

    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    let channel = node2
        .get_network_graph_channel(&out_point)
        .await
        .expect("channel info");
    assert_eq!(
        channel.update_of_node1,
        Some(ChannelUpdateInfo::from(&update_of_node1))
    );
    assert_eq!(
        channel.update_of_node2,
        Some(ChannelUpdateInfo::from(&update_of_node2))
    );
    assert_eq!(
        node2
            .get_store()
            .get_broadcast_messages(&Cursor::default(), 0)
            .into_iter()
            .filter(|message| !matches!(
                message,
                BroadcastMessageWithTimestamp::NodeAnnouncement(_)
            ))
            .count(),
        // We have two messages in node2's store, the channel announcement and the update of node 2.
        2
    );
}

#[tokio::test]
async fn test_sync_node_announcement_version() {
    init_tracing();

    let node = NetworkNode::new_with_node_name("node").await;
    let test_pub_key = get_test_pub_key();

    let [node_announcement_message_version1, node_announcement_message_version2, node_announcement_message_version3] = [
        create_fake_node_announcement_message(),
        create_fake_node_announcement_message(),
        create_fake_node_announcement_message(),
    ];
    let timestamp_version2 = node_announcement_message_version2.timestamp;
    let timestamp_version3 = node_announcement_message_version3.timestamp;

    node.mock_received_gossip_message_from_peer(
        test_pub_key,
        broadcast_message_to_gossip(&BroadcastMessage::NodeAnnouncement(
            node_announcement_message_version2,
        )),
    );
    // Wait for the broadcast message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let node_info = node.get_network_graph_node(&test_pub_key).await;
    match node_info {
        Some(n) if n.timestamp == timestamp_version2 => {}
        _ => panic!(
            "Must have version 2 announcement message, found {:?}",
            &node_info
        ),
    }

    node.mock_received_gossip_message_from_peer(
        test_pub_key,
        broadcast_message_to_gossip(&BroadcastMessage::NodeAnnouncement(
            node_announcement_message_version1,
        )),
    );
    // Wait for the broadcast message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let node_info = node.get_network_graph_node(&test_pub_key).await;
    match node_info {
        Some(n) if n.timestamp == timestamp_version2 => {}
        _ => panic!(
            "Must have version 2 announcement message, found {:?}",
            &node_info
        ),
    }

    node.mock_received_gossip_message_from_peer(
        test_pub_key,
        broadcast_message_to_gossip(&BroadcastMessage::NodeAnnouncement(
            node_announcement_message_version3,
        )),
    );
    // Wait for the broadcast message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    let node_info = node.get_network_graph_node(&test_pub_key).await;
    match node_info {
        Some(n) if n.timestamp == timestamp_version3 => {}
        _ => panic!(
            "Must have version 3 announcement message, found {:?}",
            &node_info
        ),
    }
}

// Test that we can sync the network graph with peers.
// We will first create a node and announce a fake node announcement to the network.
// Then we will create another node and connect to the first node.
// We will see if the second node has the fake node announcement.
#[tokio::test]
async fn test_sync_node_announcement_on_startup() {
    init_tracing();

    let mut node1 = NetworkNode::new_with_node_name("node1").await;
    let mut node2 = NetworkNode::new_with_node_name("node2").await;
    let test_pub_key = get_test_pub_key();

    node1.mock_received_gossip_message_from_peer(
        test_pub_key,
        broadcast_message_to_gossip(&BroadcastMessage::NodeAnnouncement(
            create_fake_node_announcement_message(),
        )),
    );
    node1.connect_to(&mut node2).await;

    // Wait for the broadcast message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let node_info = node1.get_network_graph_node(&test_pub_key).await;
    assert!(node_info.is_some());

    let node_info = node2.get_network_graph_node(&test_pub_key).await;
    assert!(node_info.is_some());
}

#[tokio::test]
async fn test_node_info_graph_sync_status() {
    init_tracing();

    let mut node = NetworkNode::new_with_node_name("graph-sync-status").await;
    assert_eq!(node.node_info().await.synced_to_graph, Some(false));

    let mut peer = NetworkNode::new_with_node_name("graph-sync-peer").await;
    node.connect_to(&mut peer).await;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if node.node_info().await.synced_to_graph == Some(true) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("active graph sync completes");

    node.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(
                peer.pubkey,
                PeerDisconnectReason::Requested,
                None,
            ),
        ))
        .expect("node alive");
    peer.expect_event(|event| match event {
        NetworkServiceEvent::PeerDisConnected(pubkey, _) => pubkey == &node.pubkey,
        _ => false,
    })
    .await;
    assert_eq!(node.node_info().await.synced_to_graph, Some(true));
}

#[tokio::test]
async fn test_node_info_graph_sync_disabled() {
    let config = NetworkNodeConfigBuilder::new()
        .fiber_config_updater(|config| config.sync_network_graph = Some(false))
        .build();
    let node = NetworkNode::new_with_config(config).await;
    assert_eq!(node.node_info().await.synced_to_graph, None);
}

#[tokio::test]
async fn test_disconnected_finished_active_sync_peer_releases_budget() {
    init_tracing();

    const LARGE_INTERVAL_MS: u64 = 3_600_000;
    let target_one_active_sync_peer = || {
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
                config.gossip_network_num_targeted_active_syncing_peers = Some(1);
            })
            .build()
    };

    let mut victim = NetworkNode::new_with_config(target_one_active_sync_peer()).await;
    let mut empty_peer = NetworkNode::new_with_node_name("empty-peer").await;

    victim.connect_to(&mut empty_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    victim
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::DisconnectPeer(
                empty_peer.pubkey,
                PeerDisconnectReason::Requested,
                None,
            ),
        ))
        .expect("victim alive");
    empty_peer
        .expect_event(|event| match event {
            NetworkServiceEvent::PeerDisConnected(pubkey, _) => pubkey == &victim.pubkey,
            _ => false,
        })
        .await;

    let mut honest_peer = NetworkNode::new_with_node_name("honest-peer").await;
    let (_, announcement) = gen_rand_node_announcement();
    honest_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement.clone()),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

    victim.connect_to(&mut honest_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    assert!(
        victim
            .get_store()
            .get_latest_node_announcement(&announcement.node_id)
            .is_some(),
        "disconnected active-sync peer must not keep consuming the active sync budget"
    );
}

#[tokio::test]
async fn test_rejected_active_sync_peer_releases_budget_while_connected() {
    init_tracing();

    const LARGE_INTERVAL_MS: u64 = 3_600_000;
    let target_one_active_sync_peer = || {
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
                config.gossip_network_num_targeted_active_syncing_peers = Some(1);
            })
            .build()
    };

    let mut victim = NetworkNode::new_with_config(target_one_active_sync_peer()).await;
    let mut rejected_peer = NetworkNode::new_with_node_name("rejected-peer").await;
    let future_sk = gen_rand_fiber_private_key();
    let future_announcement = create_node_announcement_message_with_priv_key_and_timestamp(
        &future_sk,
        now_timestamp_as_millis_u64() + 120_000,
    );
    rejected_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(future_announcement),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

    victim.connect_to(&mut rejected_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    let mut honest_peer = NetworkNode::new_with_node_name("honest-peer").await;
    let (_, announcement) = gen_rand_node_announcement();
    honest_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement.clone()),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

    victim.connect_to(&mut honest_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    assert!(
        victim
            .get_store()
            .get_latest_node_announcement(&announcement.node_id)
            .is_some(),
        "rejected connected active-sync peer must not keep consuming the active sync budget"
    );
}

#[tokio::test]
async fn test_pending_active_sync_peer_releases_budget_while_connected() {
    init_tracing();

    const LARGE_INTERVAL_MS: u64 = 3_600_000;
    let target_one_active_sync_peer = || {
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
                config.gossip_network_num_targeted_active_syncing_peers = Some(1);
            })
            .build()
    };

    let mut victim = NetworkNode::new_with_config(target_one_active_sync_peer()).await;
    let mut incomplete_peer = NetworkNode::new_with_node_name("incomplete-peer").await;
    let channel_context = ChannelTestContext::gen().await;
    let orphan_update = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        144,
        0,
        0,
        Some(now_timestamp_as_millis_u64()),
    );
    incomplete_peer
        .get_store()
        .save_channel_update(orphan_update);
    assert!(incomplete_peer
        .get_store()
        .get_latest_channel_announcement(channel_context.channel_outpoint())
        .is_none());

    victim.connect_to(&mut incomplete_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

    let mut honest_peer = NetworkNode::new_with_node_name("honest-peer").await;
    let (_, announcement) = gen_rand_node_announcement();
    honest_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement.clone()),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

    victim.connect_to(&mut honest_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    assert!(
        victim
            .get_store()
            .get_latest_node_announcement(&announcement.node_id)
            .is_some(),
        "pending active-sync peer must not keep consuming the active sync budget"
    );
}

#[tokio::test]
async fn test_non_advancing_active_sync_results_do_not_reset_stall_budget() {
    init_tracing();

    const LARGE_INTERVAL_MS: u64 = 3_600_000;
    let target_one_active_sync_peer = || {
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
                config.gossip_network_num_targeted_active_syncing_peers = Some(1);
            })
            .build()
    };

    let mut victim = NetworkNode::new_with_config(target_one_active_sync_peer()).await;
    let now = now_timestamp_as_millis_u64();
    let older_announcement = create_node_announcement_message_with_priv_key_and_timestamp(
        &gen_rand_fiber_private_key(),
        now.saturating_sub(1_000),
    );
    let newer_announcement = create_node_announcement_message_with_priv_key_and_timestamp(
        &gen_rand_fiber_private_key(),
        now,
    );
    victim
        .get_store()
        .save_node_announcement(older_announcement.clone());
    victim
        .get_store()
        .save_node_announcement(newer_announcement.clone());

    let mut stalled_peer = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("stalled-peer".to_string()))
            .fiber_config_updater(|config| config.auto_announce_node = Some(false))
            .build(),
    )
    .await;
    stalled_peer
        .gossip_actor
        .as_ref()
        .expect("gossip actor started")
        .stop(Some("manually drive active-sync responses".to_string()));
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    victim.connect_to(&mut stalled_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    let mut honest_peer = NetworkNode::new_with_node_name("honest-peer").await;
    let (_, honest_announcement) = gen_rand_node_announcement();
    honest_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(honest_announcement.clone()),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    victim.connect_to(&mut honest_peer).await;

    let channel_context = ChannelTestContext::gen().await;
    let orphan_update = channel_context.create_channel_update_of_node1(
        ChannelUpdateChannelFlags::empty(),
        144,
        0,
        0,
        Some(now_timestamp_as_millis_u64()),
    );

    let mut request_id = 0;
    victim.mock_received_gossip_message_from_peer(
        stalled_peer.pubkey,
        GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
            id: request_id,
            messages: vec![BroadcastMessage::NodeAnnouncement(newer_announcement)],
        }),
    );
    request_id += 1;
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    for _ in 0..3 {
        victim.mock_received_gossip_message_from_peer(
            stalled_peer.pubkey,
            GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                id: request_id,
                messages: vec![BroadcastMessage::ChannelUpdate(orphan_update.clone())],
            }),
        );
        request_id += 1;
        tokio::time::sleep(tokio::time::Duration::from_millis(550)).await;

        victim.mock_received_gossip_message_from_peer(
            stalled_peer.pubkey,
            GossipMessage::GetBroadcastMessagesResult(GetBroadcastMessagesResult {
                id: request_id,
                messages: vec![BroadcastMessage::NodeAnnouncement(
                    older_announcement.clone(),
                )],
            }),
        );
        request_id += 1;
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
    assert!(
        victim
            .get_store()
            .get_latest_node_announcement(&honest_announcement.node_id)
            .is_some(),
        "non-advancing validated responses must not reset the active-sync stall budget"
    );
}

#[tokio::test]
async fn test_timed_out_active_sync_peer_releases_budget_while_connected() {
    init_tracing();

    const LARGE_INTERVAL_MS: u64 = 3_600_000;
    let target_one_active_sync_peer = || {
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
                config.gossip_network_num_targeted_active_syncing_peers = Some(1);
            })
            .build()
    };

    let mut victim = NetworkNode::new_with_config(target_one_active_sync_peer()).await;
    let mut stalled_peer = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .node_name(Some("stalled-peer".to_string()))
            .fiber_config_updater(|config| config.auto_announce_node = Some(false))
            .build(),
    )
    .await;
    stalled_peer
        .gossip_actor
        .as_ref()
        .expect("gossip actor started")
        .stop(Some("drop active-sync requests".to_string()));
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    victim.connect_to(&mut stalled_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    let mut honest_peer = NetworkNode::new_with_node_name("honest-peer").await;
    let (_, announcement) = gen_rand_node_announcement();
    honest_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(announcement.clone()),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    victim.connect_to(&mut honest_peer).await;

    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;
    assert!(
        victim
            .get_store()
            .get_latest_node_announcement(&announcement.node_id)
            .is_some(),
        "timed-out active-sync peer must not keep consuming the active sync budget"
    );
}

#[tokio::test]
async fn test_repeated_rejected_active_sync_peer_is_eventually_banned() {
    init_tracing();

    const LARGE_INTERVAL_MS: u64 = 3_600_000;
    let target_one_active_sync_peer = || {
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.gossip_network_maintenance_interval_ms = Some(LARGE_INTERVAL_MS);
                config.gossip_network_num_targeted_active_syncing_peers = Some(1);
            })
            .build()
    };

    let mut victim = NetworkNode::new_with_config(target_one_active_sync_peer()).await;
    let mut rejected_peer = NetworkNode::new_with_node_name("rejected-peer").await;
    let future_sk = gen_rand_fiber_private_key();
    let future_announcement = create_node_announcement_message_with_priv_key_and_timestamp(
        &future_sk,
        now_timestamp_as_millis_u64() + 120_000,
    );
    rejected_peer.send_message_to_gossip_actor(GossipActorMessage::TryBroadcastMessages(vec![
        BroadcastMessageWithTimestamp::NodeAnnouncement(future_announcement),
    ]));
    tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;

    victim.connect_to(&mut rejected_peer).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    assert!(
        list_connected_peers(&victim).await.is_empty(),
        "peer that repeatedly fails active sync should eventually be banned and disconnected"
    );
}

#[tokio::test]
async fn test_sync_node_announcement_of_connected_nodes() {
    let [node1, node2] = NetworkNode::new_n_interconnected_nodes().await;

    // Wait for the broadcast message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let node_info = node1.get_network_graph_node(&node2.get_public_key()).await;
    assert!(node_info.is_some());

    let node_info = node2.get_network_graph_node(&node1.get_public_key()).await;
    assert!(node_info.is_some());
}

#[tokio::test]
async fn test_node_without_announced_addresses_does_not_announce_itself() {
    init_tracing();

    let silent_node_config = NetworkNodeConfigBuilder::new()
        .node_name(Some("silent-node".to_string()))
        .fiber_config_updater(|config| {
            config.announce_listening_addr = Some(false);
            config.announce_private_addr = Some(false);
            config.announced_addrs.clear();
        })
        .build();
    let mut silent_node = NetworkNode::new_with_config(silent_node_config).await;
    let mut observer = NetworkNode::new_with_node_name("observer").await;

    silent_node.connect_to(&mut observer).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    assert_eq!(
        silent_node.fiber_config.announced_addrs,
        Vec::<String>::new()
    );
    assert!(silent_node
        .get_store()
        .get_latest_node_announcement(&silent_node.pubkey)
        .is_none());
    assert!(observer
        .get_network_graph_node(&silent_node.pubkey)
        .await
        .is_none());
}

// Test that we can sync the network graph with peers.
// We will first create a node and announce a fake node announcement to the network.
// Then we will create another node and connect to the first node.
// We will see if the second node has the fake node announcement.
#[tokio::test]
async fn test_sync_node_announcement_after_restart() {
    init_tracing();

    let [mut node1, mut node2] = NetworkNode::new_n_interconnected_nodes().await;

    node2.stop().await;

    let test_pub_key = get_test_pub_key();
    node1.mock_received_gossip_message_from_peer(
        test_pub_key,
        broadcast_message_to_gossip(&BroadcastMessage::NodeAnnouncement(
            create_fake_node_announcement_message(),
        )),
    );
    node2.start().await;
    node2.connect_to(&mut node1).await;

    // Wait for the broadcast message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    let node_info = node1.get_network_graph_node(&test_pub_key).await;
    assert!(node_info.is_some());

    let node_info = node2.get_network_graph_node(&test_pub_key).await;
    assert!(node_info.is_some());
}

#[tokio::test]
async fn test_peer_disconnect_without_active_channel_skips_backoff_reconnect() {
    init_tracing();

    let [mut node1, mut node2] = NetworkNode::new_n_interconnected_nodes().await;
    let saw_debug = std::cell::Cell::new(false);
    let saw_disconnect = std::cell::Cell::new(false);

    node2.stop().await;

    node1
        .expect_to_process_event(|event| {
            match event {
                NetworkServiceEvent::DebugEvent(DebugEvent::Common(msg))
                    if msg == "PeerReconnectBackoffSkippedNoDirectChannel" =>
                {
                    saw_debug.set(true);
                }
                NetworkServiceEvent::PeerDisConnected(id, _) if id == &node2.pubkey => {
                    saw_disconnect.set(true);
                }
                _ => {}
            }
            (saw_debug.get() && saw_disconnect.get()).then_some(())
        })
        .await;
}

#[tokio::test]
async fn test_persisting_network_state() {
    let mut node = NetworkNode::new().await;
    let state = node.store.clone();
    let pubkey = node.pubkey;
    node.stop().await;
    assert!(state.get_network_actor_state(&pubkey).is_some())
}

#[tokio::test]
async fn test_persisting_bootnode() {
    let (_, address) = get_fake_peer_id_and_address();
    let address_string = format!("{}", &address);

    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |config| config.bootnode_addrs = vec![address_string])
            .build(),
    )
    .await;
    let state = node.store.clone();
    let pubkey = node.pubkey;
    node.stop().await;

    let state = state.get_network_actor_state(&pubkey).unwrap();
    let peers = state.sample_n_peers_to_connect(1);
    assert!(peers.is_empty());
}

#[tokio::test]
async fn test_exceeding_inbound_peer_budget_evicts_newest_no_channel_peer_immediately() {
    init_tracing();

    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.max_inbound_peers = Some(1);
                config.min_outbound_peers = Some(0);
            })
            .build(),
    )
    .await;
    let mut peer1 = NetworkNode::new().await;
    let mut peer2 = NetworkNode::new().await;

    peer1.connect_to(&mut target).await;

    peer2.connect_to_nonblocking(&target).await;

    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let peers = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers((), rpc_reply))
    })
    .expect("target alive")
    .expect("list peers");

    assert_eq!(
        peers.len(),
        1,
        "target should have already evicted one no-channel inbound peer before maintenance tick",
    );
    assert_eq!(
        peers[0].pubkey, peer1.pubkey,
        "target should retain the established oldest inbound no-channel peer and evict the newest"
    );
}

#[tokio::test]
async fn test_inbound_peer_with_channel_does_not_consume_no_channel_peer_budget() {
    init_tracing();

    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.max_inbound_peers = Some(1);
                config.min_outbound_peers = Some(0);
            })
            .build(),
    )
    .await;
    let mut peer_with_channel = NetworkNode::new().await;
    let mut peer_without_channel = NetworkNode::new().await;

    peer_with_channel.connect_to(&mut target).await;
    establish_channel_between_nodes(
        &mut target,
        &mut peer_with_channel,
        ChannelParameters::new(100_000_000_000, 11_800_000_000),
    )
    .await;

    peer_without_channel.connect_to_nonblocking(&target).await;

    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let peers = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers((), rpc_reply))
    })
    .expect("target alive")
    .expect("list peers");

    assert_eq!(
        peers.len(),
        2,
        "a peer with a channel should not consume the no-channel inbound peer budget",
    );
    assert!(peers
        .iter()
        .any(|peer| peer.pubkey == peer_with_channel.pubkey));
    assert!(peers
        .iter()
        .any(|peer| peer.pubkey == peer_without_channel.pubkey));
}

#[tokio::test]
async fn test_inbound_peer_with_only_closed_channels_consumes_no_channel_peer_budget() {
    init_tracing();

    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.max_inbound_peers = Some(1);
                config.min_outbound_peers = Some(0);
            })
            .build(),
    )
    .await;
    let mut peer_with_closed_channel = NetworkNode::new().await;
    let mut new_peer = NetworkNode::new().await;

    peer_with_closed_channel.connect_to(&mut target).await;
    let (channel_id, _funding_tx_hash) = establish_channel_between_nodes(
        &mut target,
        &mut peer_with_closed_channel,
        ChannelParameters::new(100_000_000_000, 11_800_000_000),
    )
    .await;

    target
        .send_shutdown(channel_id, true)
        .await
        .expect("force shutdown channel");
    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
    target
        .send_channel_shutdown_tx_confirmed_event(peer_with_closed_channel.pubkey, channel_id, true)
        .await;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    new_peer.connect_to_nonblocking(&target).await;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    let peers = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers((), rpc_reply))
    })
    .expect("target alive")
    .expect("list peers");

    assert_eq!(
        peers.len(),
        1,
        "a peer whose last channel is closed should count as a no-channel peer so budget is full",
    );
    assert_eq!(
        peers[0].pubkey, peer_with_closed_channel.pubkey,
        "target should retain the established inbound peer and evict the newest inbound peer when over budget",
    );
}

#[tokio::test]
async fn test_established_inbound_peer_can_open_channel_after_newest_no_channel_peer_evicted() {
    init_tracing();

    let funding_amount = 10_000_000_000u128;
    let open_channel_auto_accept_min_ckb_funding_amount = Some(funding_amount as u64 + 1);

    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |config| {
                config.max_inbound_peers = Some(1);
                config.min_outbound_peers = Some(0);
                config.open_channel_auto_accept_min_ckb_funding_amount =
                    open_channel_auto_accept_min_ckb_funding_amount;
            })
            .build(),
    )
    .await;
    let mut old_peer = NetworkNode::new().await;
    let mut new_peer = NetworkNode::new().await;

    old_peer.connect_to(&mut target).await;
    new_peer.connect_to_nonblocking(&target).await;

    new_peer
        .expect_event(
            |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _reason) if id == &target.pubkey),
        )
        .await;

    let peers = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(PublicNetworkCommand::ListPeers((), rpc_reply))
    })
    .expect("target alive")
    .expect("list peers");
    assert_eq!(
        peers.len(),
        1,
        "target should only retain the established inbound no-channel peer",
    );
    assert_eq!(
        peers[0].pubkey, old_peer.pubkey,
        "target should retain the established inbound peer after evicting the newest no-channel peer",
    );

    let target_pubkey = target.pubkey;
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: target_pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };

    call!(old_peer.network_actor, message)
        .expect("old peer alive")
        .expect("open channel");
    target
        .expect_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
                assert_eq!(pubkey, &old_peer.pubkey);
                true
            }
            _ => false,
        })
        .await;
}

#[tokio::test]
async fn test_invalid_gossip_from_no_channel_peer_triggers_disconnect_and_temp_ban() {
    init_tracing();

    let mut target = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;

    peer.connect_to(&mut target).await;
    target.mock_received_gossip_message_from_peer(
        peer.pubkey,
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
            messages: vec![create_invalid_node_announcement_message()],
        }),
    );

    peer.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(list_connected_peers(&target).await.is_empty());
}

#[tokio::test]
async fn test_repeated_init_message_disconnects_peer() {
    init_tracing();

    let [target, mut peer] = NetworkNode::new_n_interconnected_nodes().await;
    peer.send_init_peer_message(
        target.pubkey,
        Init {
            features: FeatureVector::default(),
            chain_hash: get_chain_hash(),
        },
    );

    tokio::time::timeout(
        Duration::from_secs(2),
        peer.expect_event(
            |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
        ),
    )
    .await
    .expect("peer sending a duplicate Init message should be disconnected");
}

#[tokio::test]
async fn test_repeated_nonexistent_channel_messages_trigger_disconnect_and_temp_ban() {
    init_tracing();

    let mut target = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;

    peer.connect_to(&mut target).await;

    for _ in 0..20 {
        peer.network_actor
            .send_message(NetworkActorMessage::new_command(
                FiberActorCommand::SendFiberMessage(FiberMessageWithTarget::new(
                    target.pubkey,
                    FiberMessage::reestablish_channel_v2(ReestablishChannelV2 {
                        channel_id: gen_rand_sha256_hash(),
                        next_ack_number: 0,
                        next_commitment_number: 0,
                        next_local_commitment_nonce: musig2::SecNonce::build([21u8; 32])
                            .build()
                            .public_nonce(),
                    }),
                )),
            ))
            .expect("peer network actor alive");
    }

    peer.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
    )
    .await;

    peer.connect_to_nonblocking(&target).await;
    peer.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
    )
    .await;

    wait_until_async_timeout(|| async { list_connected_peers(&target).await.is_empty() }).await;
}

#[tokio::test]
async fn test_rate_limited_channel_update_from_no_channel_peer_triggers_disconnect_and_temp_ban() {
    init_tracing();

    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .fiber_config_updater(|config| {
                config.gossip_policy.ban.threshold = 25;
                config.gossip_policy.inbound_channel_update =
                    crate::fiber::gossip_policy::ChannelUpdateRateLimitConfig {
                        interval_ms: 60_000,
                        burst: 1,
                    };
            })
            .build(),
    )
    .await;
    let mut peer = NetworkNode::new().await;
    let channel_context = ChannelTestContext::gen().await;
    target.store.save_channel_announcement(
        now_timestamp_as_millis_u64(),
        channel_context.channel_announcement.clone(),
    );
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

    peer.connect_to(&mut target).await;
    target.mock_received_gossip_message_from_peer(
        peer.pubkey,
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
            messages: vec![
                BroadcastMessage::ChannelUpdate(update1),
                BroadcastMessage::ChannelUpdate(update2),
            ],
        }),
    );

    peer.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(list_connected_peers(&target).await.is_empty());
}

#[tokio::test]
async fn test_invalid_gossip_from_channel_peer_is_scored_but_not_disconnected() {
    init_tracing();

    let mut target = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;

    peer.connect_to(&mut target).await;
    establish_channel_between_nodes(
        &mut target,
        &mut peer,
        ChannelParameters::new(100_000_000_000, 11_800_000_000),
    )
    .await;

    target.mock_received_gossip_message_from_peer(
        peer.pubkey,
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
            messages: vec![create_invalid_node_announcement_message()],
        }),
    );

    tokio::time::sleep(Duration::from_millis(500)).await;
    let peers = list_connected_peers(&target).await;
    assert!(
        peers
            .iter()
            .any(|connected_peer| connected_peer.pubkey == peer.pubkey),
        "peer with an active channel should stay connected even after invalid gossip"
    );
}

#[tokio::test]
async fn test_banned_no_channel_peer_is_disconnected_on_reconnect() {
    init_tracing();

    let mut target = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;

    peer.connect_to(&mut target).await;
    target.mock_received_gossip_message_from_peer(
        peer.pubkey,
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
            messages: vec![create_invalid_node_announcement_message()],
        }),
    );
    peer.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
    )
    .await;

    peer.connect_to_nonblocking(&target).await;
    peer.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerDisConnected(id, _) if id == &target.pubkey),
    )
    .await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(list_connected_peers(&target).await.is_empty());
}

#[tokio::test]
async fn test_unconfirmed_channel_announcement_does_not_ban_sender() {
    init_tracing();

    let mut target = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;
    let channel_context = ChannelTestContext::gen().await;

    peer.connect_to(&mut target).await;
    target.mock_received_gossip_message_from_peer(
        peer.pubkey,
        GossipMessage::BroadcastMessagesFilterResult(BroadcastMessagesFilterResult {
            messages: vec![BroadcastMessage::ChannelAnnouncement(
                channel_context.channel_announcement,
            )],
        }),
    );

    tokio::time::sleep(Duration::from_millis(500)).await;
    let peers = list_connected_peers(&target).await;
    assert!(
        peers
            .iter()
            .any(|connected_peer| connected_peer.pubkey == peer.pubkey),
        "sender should not be banned when channel announcement cannot be verified yet due to local chain lag"
    );
}

#[tokio::test]
async fn test_persisting_announced_nodes() {
    init_tracing();

    let mut node = NetworkNode::new_with_node_name("test").await;

    let announcement = create_fake_node_announcement_message();
    let node_pk = announcement.node_id;

    node.mock_received_gossip_message_from_peer(
        node_pk,
        broadcast_message_to_gossip(&BroadcastMessage::NodeAnnouncement(announcement)),
    );
    // Wait for the above message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    node.stop().await;
    let peers = node
        .with_network_graph(|graph| graph.sample_n_peers_to_connect(1))
        .await;
    assert!(peers.contains_key(&node_pk));
}

#[tokio::test]
async fn test_connecting_to_bootnode() {
    let boot_node = NetworkNode::new().await;
    let boot_node_address = format!("{}", boot_node.get_node_address());
    let boot_node_pubkey = &boot_node.pubkey;

    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |config| config.bootnode_addrs = vec![boot_node_address])
            .build(),
    )
    .await;

    node.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerConnected(id, _addr) if id == boot_node_pubkey),
    )
    .await;
}

#[tokio::test]
async fn test_saving_and_connecting_to_node() {
    init_tracing();

    let mut node1 = NetworkNode::new().await;
    let node1_address = node1.get_node_address().clone();

    let mut node2 = NetworkNode::new().await;
    node2.connect_to(&mut node1).await;

    node2
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::SavePeerAddress(node1_address),
        ))
        .expect("send message to network actor");

    // Wait for the above message to be processed.
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;

    node2.restart().await;

    node2.expect_event(
        |event| matches!(event, NetworkServiceEvent::PeerConnected(id, _addr) if id == &node1.pubkey),
    )
    .await;
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn test_announcement_message_serialize() {
    let capacity = 42;
    let priv_key: Privkey = get_test_priv_key();
    let pubkey = priv_key.x_only_pub_key().serialize();
    let pubkey_hash = &blake2b_256(pubkey.as_slice())[0..20];
    let tx = TransactionView::new_advanced_builder()
        .output(
            CellOutput::new_builder()
                .capacity(capacity)
                .lock(crate::ckb::contracts::get_script_by_contract(
                    crate::ckb::contracts::Contract::FundingLock,
                    pubkey_hash,
                ))
                .build(),
        )
        .output_data([0u8; 8].pack())
        .build();
    let outpoint = tx.output_pts()[0].clone();
    let (_, _, mut channel_announcement) =
        create_fake_channel_announcement_message(priv_key, capacity, outpoint);

    channel_announcement.udt_type_script = Some(ScriptBuilder::default().build());

    let serialized = bincode::serialize(&channel_announcement).unwrap();
    let deserialized: ChannelAnnouncement = bincode::deserialize(&serialized).unwrap();
    assert_eq!(channel_announcement, deserialized);

    let shutdown_info = ShutdownInfo {
        close_script: ScriptBuilder::default().build(),
        fee_rate: 100_u64,
        signature: Some(PartialSignature::max()),
    };
    let serialized = bincode::serialize(&shutdown_info).unwrap();
    let deserialized: ShutdownInfo = bincode::deserialize(&serialized).unwrap();
    assert_eq!(shutdown_info, deserialized);
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn test_send_payment_validate_payment_hash() {
    let send_command = SendPaymentCommand {
        target_pubkey: Some(gen_rand_fiber_public_key()),
        amount: Some(10000),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibd);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("payment_hash is missing"));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn test_send_payment_validate_amount() {
    let send_command = SendPaymentCommand {
        target_pubkey: Some(gen_rand_fiber_public_key()),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibd);
    assert!(result.is_err());
    assert!(result.unwrap_err().contains("amount is missing"));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn test_send_payment_validate_invoice() {
    use crate::invoice::Attribute;
    use secp256k1::Secp256k1;

    let gen_payment_hash = gen_rand_sha256_hash();
    let (private_key, public_key) = gen_rand_secp256k1_keypair_tuple();

    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1280))
        .payment_hash(gen_payment_hash)
        .fallback_address("address".to_string())
        .expiry_time(Duration::from_secs(1024))
        .payee_pub_key(public_key)
        .add_attr(Attribute::Description("description".to_string()))
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &private_key))
        .unwrap();

    let invoice_encoded = invoice.to_string();
    let send_command = SendPaymentCommand {
        target_pubkey: Some(gen_rand_fiber_public_key()),
        invoice: Some(invoice_encoded.clone()),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .contains("target_pubkey does not match the invoice"));

    let send_command = SendPaymentCommand {
        amount: Some(10),
        invoice: Some(invoice_encoded.clone()),
        ..Default::default()
    };

    // keysend is set with invoice, should be error
    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .contains("amount does not match the invoice"));

    let send_command = SendPaymentCommand {
        invoice: Some(invoice_encoded.clone()),
        keysend: Some(true),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_err());

    // normal invoice send payment
    let send_command = SendPaymentCommand {
        invoice: Some(invoice_encoded.clone()),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_ok());

    // normal keysend send payment
    let send_command = SendPaymentCommand {
        target_pubkey: Some(gen_rand_fiber_public_key()),
        amount: Some(10),
        keysend: Some(true),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_ok());

    // When the invoice does not specify a final TLC delta, an explicit command
    // value below the effective 24-hour minimum must be rejected before sending.
    let shorter_delta = 12 * 60 * 60 * 1000;
    let send_command = SendPaymentCommand {
        final_tlc_expiry_delta: Some(shorter_delta),
        invoice: Some(invoice_encoded.clone()),
        ..Default::default()
    };

    let err = SendPaymentData::new(send_command, Currency::Fibb).unwrap_err();
    assert!(err.contains("final_tlc_expiry_delta is below the invoice minimum"));

    // Callers may still request a longer final-hop delta.
    let longer_delta = 48 * 60 * 60 * 1000;
    let send_command = SendPaymentCommand {
        final_tlc_expiry_delta: Some(longer_delta),
        invoice: Some(invoice_encoded.clone()),
        ..Default::default()
    };

    let payment_data = SendPaymentData::new(send_command, Currency::Fibb).unwrap();
    assert_eq!(payment_data.final_tlc_expiry_delta, longer_delta);

    // invoice with invalid final_tlc_expiry_delta
    let invoice = InvoiceBuilder::new(Currency::Fibb)
        .amount(Some(1280))
        .payment_hash(gen_payment_hash)
        .fallback_address("address".to_string())
        .expiry_time(Duration::from_secs(1024))
        .payee_pub_key(public_key)
        .add_attr(Attribute::FinalHtlcMinimumExpiryDelta(11))
        .add_attr(Attribute::Description("description".to_string()))
        .build_with_sign(|hash| Secp256k1::new().sign_ecdsa_recoverable(hash, &private_key))
        .unwrap();
    let invoice_encoded = invoice.to_string();
    let send_command = SendPaymentCommand {
        invoice: Some(invoice_encoded.clone()),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .contains("invalid final_tlc_expiry_delta"));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn test_send_payment_validate_htlc_expiry_delta() {
    let send_command = SendPaymentCommand {
        target_pubkey: Some(gen_rand_fiber_public_key()),
        amount: Some(1000),
        payment_hash: Some(gen_rand_sha256_hash()),
        final_tlc_expiry_delta: Some(100),
        ..Default::default()
    };

    let result = SendPaymentData::new(send_command, Currency::Fibb);
    assert!(result.is_err());
    assert!(result
        .unwrap_err()
        .contains("invalid final_tlc_expiry_delta"));
}

#[tokio::test]
async fn test_abort_funding_on_building_funding_tx() {
    init_tracing();

    let funding_amount_a = 10_000_000_000u128;
    let funding_amount_b: u128 = u64::MAX as u128 + 1 - funding_amount_a;
    let mut node_a = NetworkNode::new().await;
    let mut node_b = NetworkNode::new().await;
    node_a.connect_to(&mut node_b).await;

    // Use a huge amount to fail the funding
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: node_b.pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount: funding_amount_a,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    let open_channel_result = call!(node_a.network_actor, message)
        .expect("node_a alive")
        .expect("open channel success");

    node_b
        .expect_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
                assert_eq!(pubkey, &node_a.pubkey);
                true
            }
            _ => false,
        })
        .await;
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: open_channel_result.channel_id,
                funding_amount: funding_amount_b,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    };
    let accept_channel_result = call!(node_b.network_actor, message).expect("node_b alive");

    assert!(accept_channel_result.is_err());
}

#[derive(Clone, Debug)]
struct CkbTxFailureMockMiddleware;
#[async_trait::async_trait]
impl MockChainActorMiddleware for CkbTxFailureMockMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ActorRef<CkbChainMessage>,
        message: CkbChainMessage,
        _state: &mut MockChainActorState,
    ) -> Result<Option<CkbChainMessage>, ActorProcessingErr> {
        match message {
            CkbChainMessage::CreateTxTracer(tracer) => {
                let _ = tracer.callback.send(CkbTxTracingResult::new(
                    tracer.tx_hash,
                    TxStatus::Rejected("mock".to_string()),
                ));
                Ok(None)
            }
            _ => Ok(Some(message)),
        }
    }

    fn clone_box(&self) -> Box<dyn MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Debug)]
struct HoldFirstSign(Option<tokio::sync::mpsc::Sender<CkbChainMessage>>);

#[cfg(not(target_arch = "wasm32"))]
#[async_trait::async_trait]
impl MockChainActorMiddleware for HoldFirstSign {
    async fn handle(
        &mut self,
        _: ActorRef<CkbChainMessage>,
        message: CkbChainMessage,
        _: &mut MockChainActorState,
    ) -> Result<Option<CkbChainMessage>, ActorProcessingErr> {
        if matches!(message, CkbChainMessage::Sign(..)) {
            if let Some(first) = self.0.take() {
                first.send(message).await.unwrap();
                return Ok(None);
            }
        }
        Ok(Some(message))
    }

    fn clone_box(&self) -> Box<dyn MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_open_channel_retries_timed_out_sign_funding_tx() {
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let mut opener = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .mock_chain_actor_middleware(Box::new(HoldFirstSign(Some(tx))))
            .build(),
    )
    .await;
    let mut peer = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .fiber_config_updater(|config| {
                config.auto_accept_channel_ckb_funding_amount =
                    Some(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
            })
            .build(),
    )
    .await;
    opener.connect_to(&mut peer).await;
    open_channel_from_peer(&opener, peer.pubkey, 100_000_000_000).await;

    let CkbChainMessage::Sign(_, first_reply) =
        tokio::time::timeout(event_wait_timeout(), rx.recv())
            .await
            .expect("signing request did not arrive")
            .expect("chain actor dropped")
    else {
        panic!("expected signing request");
    };
    // Keep the reply port alive: the call must time out, not fail with SenderError.
    tokio::time::pause();
    tokio::time::advance(
        first_reply.get_timeout().expect("signing deadline") + Duration::from_millis(1),
    )
    .await;
    tokio::time::resume();
    opener
        .expect_event(|e| matches!(e, NetworkServiceEvent::ChannelReady(..)))
        .await;
    assert!(first_reply.is_closed());
}

#[derive(Clone, Debug, Default)]
struct SignFundingTxFailureMockMiddleware {
    attempted: bool,
}
#[async_trait::async_trait]
impl MockChainActorMiddleware for SignFundingTxFailureMockMiddleware {
    async fn handle(
        &mut self,
        _inner_self: ActorRef<CkbChainMessage>,
        message: CkbChainMessage,
        _state: &mut MockChainActorState,
    ) -> Result<Option<CkbChainMessage>, ActorProcessingErr> {
        match message {
            CkbChainMessage::Sign(_tx, reply_port) => {
                use crate::ckb::FundingError;
                use ckb_sdk::unlock::UnlockError;
                assert!(!self.attempted, "permanent signing errors must not retry");
                self.attempted = true;
                let error = FundingError::CkbTxUnlockError(UnlockError::Other(anyhow!(
                    "Mock signing failure for testing"
                )));
                let _ = reply_port.send(Err(error));
                Ok(None)
            }
            _ => Ok(Some(message)),
        }
    }

    fn clone_box(&self) -> Box<dyn MockChainActorMiddleware> {
        Box::new(self.clone())
    }
}

#[tokio::test]
async fn test_abort_funding_on_committing_funding_tx_on_chain() {
    let funding_amount_a = 10_000_000_000u128;
    let funding_amount_b: u128 = funding_amount_a;
    let middleware = Box::new(CkbTxFailureMockMiddleware);
    let mut node_a = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .mock_chain_actor_middleware(middleware.clone())
            .build(),
    )
    .await;
    let mut node_b = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .mock_chain_actor_middleware(middleware)
            .build(),
    )
    .await;
    node_a.connect_to(&mut node_b).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: node_b.pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount: funding_amount_a,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    let open_channel_result = call!(node_a.network_actor, message)
        .expect("node_a alive")
        .expect("open channel success");

    node_b
        .expect_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
                assert_eq!(pubkey, &node_a.pubkey);
                true
            }
            _ => false,
        })
        .await;
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: open_channel_result.channel_id,
                funding_amount: funding_amount_b,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    };
    let accept_channel_result = call!(node_b.network_actor, message)
        .expect("node_b alive")
        .expect("accept channel success");
    let channel_id = accept_channel_result.new_channel_id;
    node_b
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelFundingAborted(id) if *id == channel_id
            )
        })
        .await;
    node_a
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelFundingAborted(id) if *id == channel_id
            )
        })
        .await;
}

#[tokio::test]
async fn test_abort_funding_on_sign_funding_tx_failure() {
    let funding_amount_a = 10_000_000_000u128;
    let funding_amount_b: u128 = funding_amount_a;
    // Put middleware on both nodes since either one might trigger signing
    let middleware = Box::new(SignFundingTxFailureMockMiddleware::default());
    let mut node_a = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .mock_chain_actor_middleware(middleware.clone())
            .build(),
    )
    .await;
    let mut node_b = NetworkNode::new_with_config(
        NetworkNodeConfig::builder()
            .mock_chain_actor_middleware(middleware)
            .build(),
    )
    .await;
    node_a.connect_to(&mut node_b).await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: node_b.pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount: funding_amount_a,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };
    let open_channel_result = call!(node_a.network_actor, message)
        .expect("node_a alive")
        .expect("open channel success");

    node_b
        .expect_event(|event| match event {
            NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
                assert_eq!(pubkey, &node_a.pubkey);
                true
            }
            _ => false,
        })
        .await;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: open_channel_result.channel_id,
                funding_amount: funding_amount_b,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    };
    let accept_channel_result = call!(node_b.network_actor, message)
        .expect("node_b alive")
        .expect("accept channel success");
    let channel_id = accept_channel_result.new_channel_id;

    // Wait for the signing to fail and funding to be aborted
    // The SignFundingTx command will be triggered during the channel setup process
    // When signing fails, it should send TxAbort and abort funding
    // Give some time for the channel setup to progress and trigger signing
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Wait for funding to be aborted on both nodes
    // The node that attempts to sign (node_a with the middleware) will abort first
    node_a
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelFundingAborted(id) if *id == channel_id
            )
        })
        .await;

    // Node B should receive the TxAbort message and also abort funding
    node_b
        .expect_event(|event| {
            matches!(
                event,
                NetworkServiceEvent::ChannelFundingAborted(id) if *id == channel_id
            )
        })
        .await;

    // Verify diagnostic failure details are stored in ChannelOpenRecord for both nodes
    let record_a = node_a
        .store
        .get_channel_open_record(&channel_id)
        .expect("node_a record");
    assert!(record_a.failure_detail.is_some());
    let detail_a = record_a.failure_detail.unwrap();
    assert!(
        detail_a.contains(&format!("{}", channel_id)),
        "detail_a must contain channel_id: {}",
        detail_a
    );
    assert!(
        detail_a.contains("AwaitingTxSignatures") || detail_a.contains("TxAbort"),
        "detail_a must contain phase or TxAbort: {}",
        detail_a
    );

    let record_b = node_b
        .store
        .get_channel_open_record(&channel_id)
        .expect("node_b record");
    assert!(record_b.failure_detail.is_some());
    let detail_b = record_b.failure_detail.unwrap();
    assert!(
        detail_b.contains(&format!("{}", channel_id)),
        "detail_b must contain channel_id: {}",
        detail_b
    );
    assert!(
        detail_b.contains("AwaitingTxSignatures") || detail_b.contains("TxAbort"),
        "detail_b must contain phase or TxAbort: {}",
        detail_b
    );
    let root_cause = "Mock signing failure for testing";
    assert!(
        detail_a.contains(root_cause) || detail_b.contains(root_cause),
        "one node must retain the local root cause: detail_a={}, detail_b={}",
        detail_a,
        detail_b
    );
    assert!(
        !(detail_a.contains(root_cause) && detail_b.contains(root_cause)),
        "the local root cause must not be forwarded to both nodes: detail_a={}, detail_b={}",
        detail_a,
        detail_b
    );
}

#[tokio::test]
async fn test_to_be_accepted_channels_number_limit() {
    let funding_amount = 10_000_000_000u128;
    let open_channel_auto_accept_min_ckb_funding_amount = Some(funding_amount as u64 + 1);
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |config| {
                config.to_be_accepted_channels_number_limit = Some(2);
                // Ensure channel is not accepted automatically
                config.open_channel_auto_accept_min_ckb_funding_amount =
                    open_channel_auto_accept_min_ckb_funding_amount;
            })
            .build(),
    )
    .await;
    let mut peer = NetworkNode::new().await;
    node.connect_to(&mut peer).await;

    let node_pubkey = node.pubkey;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: node_pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
    node.expect_event(|event| match event {
        NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
            assert_eq!(pubkey, &peer.pubkey);
            true
        }
        _ => false,
    })
    .await;

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
    node.expect_event(|event| match event {
        NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
            assert_eq!(pubkey, &peer.pubkey);
            true
        }
        _ => false,
    })
    .await;

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
    node.expect_debug_event("ChannelPendingToBeRejected").await;

    let mut another_peer = NetworkNode::new().await;
    node.connect_to(&mut another_peer).await;
    open_channel_from_peer(&another_peer, node.pubkey, funding_amount).await;
    node.expect_event(|event| match event {
        NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
            assert_eq!(pubkey, &another_peer.pubkey);
            true
        }
        _ => false,
    })
    .await;
}

async fn open_channel_from_peer(peer: &NetworkNode, target_pubkey: Pubkey, funding_amount: u128) {
    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: target_pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
}

async fn expect_channel_created(node: &mut NetworkNode, pubkey: Pubkey) {
    node.expect_event(|event| {
        matches!(
            event,
            NetworkServiceEvent::ChannelCreated(event_pubkey, _) if event_pubkey == &pubkey
        )
    })
    .await;
}

#[tokio::test]
async fn test_auto_accept_pending_channels_global_number_limit() {
    let funding_amount = 100_000_000_000u128;
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.pending_channels_number_limit = Some(2);
                config.auto_accept_channel_ckb_funding_amount =
                    Some(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
            })
            .build(),
    )
    .await;
    let mut first_peer = NetworkNode::new().await;
    let mut second_peer = NetworkNode::new().await;

    first_peer.connect_to(&mut node).await;
    second_peer.connect_to(&mut node).await;

    open_channel_from_peer(&first_peer, node.pubkey, funding_amount).await;
    expect_channel_created(&mut node, first_peer.pubkey).await;

    open_channel_from_peer(&first_peer, node.pubkey, funding_amount).await;
    expect_channel_created(&mut node, first_peer.pubkey).await;

    open_channel_from_peer(&second_peer, node.pubkey, funding_amount).await;
    node.expect_debug_event("ChannelPendingToBeRejected").await;
}

#[tokio::test]
async fn test_auto_accept_pending_channels_peer_number_limit() {
    let funding_amount = 100_000_000_000u128;
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.to_be_accepted_channels_number_limit = Some(2);
                config.pending_channels_number_limit = Some(10);
                config.auto_accept_channel_ckb_funding_amount =
                    Some(DEFAULT_AUTO_ACCEPT_CHANNEL_CKB_FUNDING_AMOUNT);
            })
            .build(),
    )
    .await;
    let mut first_peer = NetworkNode::new().await;
    let mut second_peer = NetworkNode::new().await;

    first_peer.connect_to(&mut node).await;
    second_peer.connect_to(&mut node).await;

    open_channel_from_peer(&first_peer, node.pubkey, funding_amount).await;
    expect_channel_created(&mut node, first_peer.pubkey).await;

    open_channel_from_peer(&first_peer, node.pubkey, funding_amount).await;
    expect_channel_created(&mut node, first_peer.pubkey).await;

    open_channel_from_peer(&first_peer, node.pubkey, funding_amount).await;
    node.expect_debug_event("ChannelPendingToBeRejected").await;

    open_channel_from_peer(&second_peer, node.pubkey, funding_amount).await;
    expect_channel_created(&mut node, second_peer.pubkey).await;
}

#[tokio::test]
async fn test_malicious_open_channel_reserved_overflow_rejected_before_pending_accept() {
    let mut node = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;
    node.connect_to(&mut peer).await;

    let rand_privkey = gen_rand_fiber_private_key();
    let rand_nonce = SecNonce::build(rand_privkey.as_ref())
        .build()
        .public_nonce();
    let open_channel = OpenChannelV2 {
        chain_hash: get_chain_hash(),
        channel_id: gen_rand_sha256_hash(),
        funding_udt_type_script: None,
        funding_amount: 9_900_000_000,
        shutdown_script: Default::default(),
        reserved_ckb_amount: u64::MAX,
        funding_fee_rate: DEFAULT_FEE_RATE,
        commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
        commitment_delay_epoch: EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1)
            .full_value(),
        max_tlc_value_in_flight: 0,
        max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
        channel_flags: ChannelFlags::empty(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        initial_commitment_nonce: rand_nonce.clone(),
        channel_announcement_nonce: None,
        channel_features: 1,
    };

    node.network_actor
        .send_message(NetworkActorMessage::new_event(
            PublicNetworkEvent::FiberMessage(
                peer.pubkey,
                FiberMessage::open_channel_v2(open_channel),
                None,
            ),
        ))
        .expect("network actor alive");

    node.expect_debug_event("ChannelPendingToBeRejected").await;

    let pending = call!(node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("network actor alive")
    .expect("pending channels");
    assert!(
        pending.is_empty(),
        "malicious OpenChannel must not enter pending accept list: {pending:?}"
    );
}

#[tokio::test]
async fn test_malicious_open_channel_excessive_funding_fee_rate_rejected_before_pending_accept() {
    let mut node = NetworkNode::new().await;
    let mut peer = NetworkNode::new().await;
    node.connect_to(&mut peer).await;

    let rand_privkey = gen_rand_fiber_private_key();
    let rand_nonce = SecNonce::build(rand_privkey.as_ref())
        .build()
        .public_nonce();
    let open_channel = OpenChannelV2 {
        chain_hash: get_chain_hash(),
        channel_id: gen_rand_sha256_hash(),
        funding_udt_type_script: None,
        funding_amount: 100_000_000_000,
        shutdown_script: Default::default(),
        reserved_ckb_amount: 100_000_000_000,
        funding_fee_rate: MAX_FUNDING_FEE_RATE + 1,
        commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
        commitment_delay_epoch: EpochNumberWithFraction::new(MIN_COMMITMENT_DELAY_EPOCHS, 0, 1)
            .full_value(),
        max_tlc_value_in_flight: 0,
        max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
        channel_flags: ChannelFlags::empty(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        initial_commitment_nonce: rand_nonce.clone(),
        channel_announcement_nonce: None,
        channel_features: 1,
    };

    node.network_actor
        .send_message(NetworkActorMessage::new_event(
            PublicNetworkEvent::FiberMessage(
                peer.pubkey,
                FiberMessage::open_channel_v2(open_channel),
                None,
            ),
        ))
        .expect("network actor alive");

    node.expect_debug_event("ChannelPendingToBeRejected").await;

    let pending = call!(node.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("network actor alive")
    .expect("pending channels");
    assert!(
        pending.is_empty(),
        "an OpenChannel with an excessive funding fee rate must not enter the pending accept list: {pending:?}"
    );
}

#[tokio::test]
async fn test_to_be_accepted_channels_bytes_limit() {
    init_tracing();

    let rand_privkey = gen_rand_fiber_private_key();
    let rand_nonce = SecNonce::build(rand_privkey.as_ref())
        .build()
        .public_nonce();
    // Create an OpenChannel instance that has the same size as the once created by node
    let open_channel = OpenChannelV2 {
        chain_hash: gen_rand_sha256_hash(),
        channel_id: gen_rand_sha256_hash(),
        funding_udt_type_script: None,
        funding_amount: 0,
        shutdown_script: Default::default(),
        reserved_ckb_amount: 0,
        funding_fee_rate: 0,
        commitment_fee_rate: 0,
        commitment_delay_epoch: 0,
        max_tlc_value_in_flight: 0,
        max_tlc_number_in_flight: 0,
        channel_flags: ChannelFlags::empty(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        initial_commitment_nonce: rand_nonce.clone(),
        // public channel must set this
        channel_announcement_nonce: Some(rand_nonce),
        channel_features: 1,
    };
    let single_open_channel_size = open_channel.mem_size();
    tracing::info!(
        "single open_channel mem size is {}",
        single_open_channel_size
    );

    let funding_amount = 10_000_000_000u128;
    let open_channel_auto_accept_min_ckb_funding_amount = Some(funding_amount as u64 + 1);
    let mut node = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(move |config| {
                config.to_be_accepted_channels_bytes_limit = Some(single_open_channel_size * 2);
                // Ensure channel is not accepted automatically
                config.open_channel_auto_accept_min_ckb_funding_amount =
                    open_channel_auto_accept_min_ckb_funding_amount;
            })
            .build(),
    )
    .await;
    let mut peer = NetworkNode::new().await;
    node.connect_to(&mut peer).await;

    let node_pubkey = node.pubkey;

    let message = |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::OpenChannel(
            OpenChannelCommand {
                pubkey: node_pubkey,
                public: true,
                one_way: false,
                shutdown_script: None,
                funding_amount,
                funding_udt_type_script: None,
                commitment_fee_rate: None,
                commitment_delay_epoch: None,
                funding_fee_rate: None,
                tlc_expiry_delta: None,
                tlc_min_value: None,
                tlc_fee_proportional_millionths: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
            },
            rpc_reply,
        ))
    };

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
    node.expect_event(|event| match event {
        NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
            assert_eq!(pubkey, &peer.pubkey);
            true
        }
        _ => false,
    })
    .await;

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
    node.expect_event(|event| match event {
        NetworkServiceEvent::ChannelPendingToBeAccepted(pubkey, _channel_id) => {
            assert_eq!(pubkey, &peer.pubkey);
            true
        }
        _ => false,
    })
    .await;

    call!(peer.network_actor, message)
        .expect("peer alive")
        .expect("open channel");
    node.expect_debug_event("ChannelPendingToBeRejected").await;
}

fn make_test_open_channel_v2(
    channel_id: Hash256,
    funding_amount: u128,
    commitment_delay_epochs: u64,
) -> OpenChannelV2 {
    let rand_privkey = gen_rand_fiber_private_key();
    let rand_nonce = SecNonce::build(rand_privkey.as_ref())
        .build()
        .public_nonce();
    OpenChannelV2 {
        chain_hash: get_chain_hash(),
        channel_id,
        funding_udt_type_script: None,
        funding_amount,
        shutdown_script: Default::default(),
        reserved_ckb_amount: 100_000_000_000,
        funding_fee_rate: DEFAULT_FEE_RATE,
        commitment_fee_rate: DEFAULT_COMMITMENT_FEE_RATE,
        commitment_delay_epoch: EpochNumberWithFraction::new(commitment_delay_epochs, 0, 1)
            .full_value(),
        max_tlc_value_in_flight: 0,
        max_tlc_number_in_flight: MAX_TLC_NUMBER_IN_FLIGHT,
        channel_flags: ChannelFlags::empty(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        initial_commitment_nonce: rand_nonce,
        channel_announcement_nonce: None,
        channel_features: 1,
    }
}

#[tokio::test]
async fn test_failing_auto_accept_offers_respect_unaccepted_limit_and_eviction() {
    init_tracing();

    // pending_channels_number_limit = 4 => unaccepted_channel_global_limit = 2.
    // tlc_expiry_delta = 1 epoch => commitment_delay_epoch = 1 passes auto-accept,
    // while commitment_delay_epoch = 2 fails check_tlc_delta_with_epochs.
    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                config.pending_channels_number_limit = Some(4);
                config.open_channel_auto_accept_min_ckb_funding_amount = Some(50_000_000_000);
                config.auto_accept_channel_ckb_funding_amount = Some(10_000_000_000);
                config.tlc_expiry_delta = Some(MILLI_SECONDS_PER_EPOCH);
            })
            .build(),
    )
    .await;
    let mut attacker = NetworkNode::new().await;
    let mut honest = NetworkNode::new().await;
    attacker.connect_to(&mut target).await;
    honest.connect_to(&mut target).await;

    // 1. Attacker sends 4 offers that meet the auto-accept funding threshold but fail
    //    auto-accept parameter validation (commitment_delay_epoch = 2 > tlc_expiry_delta).
    //    Only unaccepted_channel_global_limit (2) may enter the pending queue; the remaining
    //    2 must be rejected rather than bypassing the unaccepted limit.
    let mut attacker_ids = Vec::new();
    for tag in [0xa1u8, 0xa2, 0xa3, 0xa4] {
        let id = Hash256::from([tag; 32]);
        attacker_ids.push(id);
        let msg = make_test_open_channel_v2(id, 60_000_000_000, 2);
        target
            .network_actor
            .send_message(NetworkActorMessage::new_event(
                PublicNetworkEvent::FiberMessage(
                    attacker.pubkey,
                    FiberMessage::open_channel_v2(msg),
                    None,
                ),
            ))
            .expect("target alive");
        if attacker_ids.len() <= 2 {
            target
                .expect_event(|event| {
                    matches!(event, NetworkServiceEvent::ChannelPendingToBeAccepted(_, cid) if *cid == id)
                })
                .await;
            target.expect_debug_event("ChannelAutoAcceptFailed").await;
        } else {
            target
                .expect_debug_event("ChannelPendingToBeRejected")
                .await;
        }
    }

    // Also verify another failing auto-accept parameter check (total CKB overflow) cannot
    // bypass unaccepted_channel_global_limit.
    let overflow_offer =
        make_test_open_channel_v2(Hash256::from([0xa5u8; 32]), u64::MAX as u128, 1);
    target
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            PublicNetworkEvent::FiberMessage(
                attacker.pubkey,
                FiberMessage::open_channel_v2(overflow_offer),
                None,
            ),
        ))
        .expect("target alive");
    target
        .expect_debug_event("ChannelPendingToBeRejected")
        .await;

    let pending = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("target alive")
    .expect("pending channels");
    assert_eq!(
        pending.len(),
        2,
        "failing auto-accept offers must be capped at unaccepted_channel_global_limit (2)"
    );

    // 2. Honest peer with 0 offers sends a manual-accept offer: fair eviction must evict
    //    attacker's oldest offer and admit honest peer's offer.
    let honest_manual_id = Hash256::from([0xe1u8; 32]);
    let honest_manual = make_test_open_channel_v2(honest_manual_id, 10_000_000_000, 1);
    target
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            PublicNetworkEvent::FiberMessage(
                honest.pubkey,
                FiberMessage::open_channel_v2(honest_manual),
                None,
            ),
        ))
        .expect("target alive");
    target
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::PendingChannelOfferExpired(cid) if *cid == attacker_ids[0])
        })
        .await;
    target
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelPendingToBeAccepted(_, cid) if *cid == honest_manual_id)
        })
        .await;
    target.expect_debug_event("ChannelAutoAcceptFailed").await;

    let pending = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("target alive")
    .expect("pending channels");
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|c| c.channel_id == honest_manual_id));
    assert!(!pending.iter().any(|c| c.channel_id == attacker_ids[0]));

    // 3. Honest peer sends a valid auto-accept offer: pending_channels_number_limit (4) still
    //    has headroom (2 < 4), so it must be auto-accepted and leave the pending queue.
    let honest_auto_id = Hash256::from([0xe2u8; 32]);
    let honest_auto = make_test_open_channel_v2(honest_auto_id, 60_000_000_000, 1);
    target
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            PublicNetworkEvent::FiberMessage(
                honest.pubkey,
                FiberMessage::open_channel_v2(honest_auto),
                None,
            ),
        ))
        .expect("target alive");
    target
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelPendingToBeAccepted(_, cid) if *cid == honest_auto_id)
        })
        .await;
    target
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelCreated(pubkey, _) if *pubkey == honest.pubkey)
        })
        .await;

    let pending = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("target alive")
    .expect("pending channels");
    assert_eq!(pending.len(), 2);
    assert!(!pending.iter().any(|c| c.channel_id == honest_auto_id));
}

#[tokio::test]
async fn test_accept_channel_invalid_params_preserves_offer_and_allows_retry() {
    init_tracing();

    let mut target = NetworkNode::new_with_config(
        NetworkNodeConfigBuilder::new()
            .fiber_config_updater(|config| {
                // Keep inbound offer pending manual acceptance.
                config.open_channel_auto_accept_min_ckb_funding_amount = Some(200_000_000_000);
            })
            .build(),
    )
    .await;
    let mut peer = NetworkNode::new().await;
    peer.connect_to(&mut target).await;

    let temp_id = Hash256::from([0xb1u8; 32]);
    let offer = make_test_open_channel_v2(temp_id, 100_000_000_000, 1);
    target
        .network_actor
        .send_message(NetworkActorMessage::new_event(
            PublicNetworkEvent::FiberMessage(
                peer.pubkey,
                FiberMessage::open_channel_v2(offer),
                None,
            ),
        ))
        .expect("target alive");
    target
        .expect_event(|event| {
            matches!(event, NetworkServiceEvent::ChannelPendingToBeAccepted(_, cid) if *cid == temp_id)
        })
        .await;

    // 1. Invalid max_tlc_number_in_flight (> MAX_TLC_NUMBER_IN_FLIGHT) must fail with
    //    InvalidParameter and preserve both the pending offer and its WaitingForPeer record.
    let err = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: temp_id,
                funding_amount: 10_000_000_000,
                shutdown_script: None,
                max_tlc_number_in_flight: Some(MAX_TLC_NUMBER_IN_FLIGHT + 1),
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    })
    .expect("target alive")
    .expect_err("max_tlc_number_in_flight > 125 must be rejected");
    assert!(
        err.contains("Local max TLC number in flight"),
        "unexpected error: {err}"
    );

    // 2. Total CKB funding amount overflow (individual local funding passes
    //    get_funding_and_reserved_amount, but local + remote exceeds max_ckb_amount in
    //    check_accept_channel_parameters_for_values) must fail and preserve the pending offer.
    let err = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: temp_id,
                funding_amount: (u64::MAX as u128) - 50_000_000_000,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    })
    .expect("target alive")
    .expect_err("total CKB amount overflow must be rejected");
    assert!(
        err.contains("total funding amount"),
        "unexpected error: {err}"
    );

    // 3. Invalid tlc_fee_proportional_millionths must fail and preserve the pending offer.
    let err = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: temp_id,
                funding_amount: 10_000_000_000,
                shutdown_script: None,
                max_tlc_number_in_flight: None,
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: Some(MAX_TLC_FEE_PROPORTIONAL_MILLIONTHS + 1),
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    })
    .expect("target alive")
    .expect_err("invalid tlc_fee_proportional_millionths must be rejected");
    assert!(
        err.contains("TLC fee proportional millionths"),
        "unexpected error: {err}"
    );

    // Offer is still present in to_be_accepted_channels and record is still WaitingForPeer.
    let pending = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("target alive")
    .expect("pending channels");
    assert!(
        pending.iter().any(|c| c.channel_id == temp_id),
        "pending offer must survive failed AcceptChannel validations"
    );
    let record = target.store.get_channel_open_record(&temp_id);
    assert!(
        record
            .as_ref()
            .is_some_and(|r| r.status == ChannelOpeningStatus::WaitingForPeer),
        "expected WaitingForPeer record before retry, got {record:?}"
    );

    // 4. Retrying AcceptChannel with valid parameters succeeds and moves the ChannelOpenRecord
    //    from temp_id to the final channel id (no orphaned WaitingForPeer record).
    let accepted = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::AcceptChannel(
            AcceptChannelCommand {
                temp_channel_id: temp_id,
                funding_amount: 10_000_000_000,
                shutdown_script: None,
                max_tlc_number_in_flight: Some(100),
                max_tlc_value_in_flight: None,
                min_tlc_value: None,
                tlc_fee_proportional_millionths: None,
                tlc_expiry_delta: None,
            },
            rpc_reply,
        ))
    })
    .expect("target alive")
    .expect("valid retry must succeed");

    let pending_after = call!(target.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::GetPendingAcceptChannels(rpc_reply))
    })
    .expect("target alive")
    .expect("pending channels");
    assert!(!pending_after.iter().any(|c| c.channel_id == temp_id));
    assert!(
        target.store.get_channel_open_record(&temp_id).is_none()
            || accepted.new_channel_id == temp_id,
        "temp_id ChannelOpenRecord must not remain orphaned after retry succeeds"
    );
    assert!(
        target
            .store
            .get_channel_open_record(&accepted.new_channel_id)
            .is_some(),
        "final channel_id must have a ChannelOpenRecord"
    );
}

#[tokio::test]
async fn test_node_announcement_timestamp_stays_monotonic_after_clock_step_back() {
    init_tracing();
    let node = NetworkNode::new_with_node_name("monotonic-na-node").await;

    // Seed the store with a previously broadcast NodeAnnouncement signed while the
    // node's wall clock was 30 seconds ahead of the current system clock (within the
    // 60s gossip drift window, simulating an NTP step-back).
    let future_ts = now_timestamp_as_millis_u64().saturating_add(30_000);
    let prior_announcement = NodeAnnouncement::new_signed(
        Default::default(),
        FeatureVector::default(),
        node.listening_addrs.clone(),
        &node.private_key,
        crate::fiber::network::get_chain_hash(),
        future_ts,
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    node.store.save_node_announcement(prior_announcement);
    assert_eq!(
        node.store
            .get_latest_node_announcement_timestamp(&node.pubkey),
        Some(future_ts)
    );

    // Clear the in-memory announcement cache (equivalent to a restart or feature update)
    // and trigger a fresh NodeAnnouncement broadcast; its timestamp must advance strictly
    // past `future_ts` rather than regressing to wall-clock `now`.
    node.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::UpdateFeatures(FeatureVector::default()),
        ))
        .expect("network actor alive");

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    loop {
        if let Some(latest_ts) = node
            .store
            .get_latest_node_announcement_timestamp(&node.pubkey)
        {
            if latest_ts > future_ts {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "NodeAnnouncement timestamp did not advance past future_ts ({future_ts}) after clock step-back"
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn test_node_announcement_does_not_cache_stale_drift_fallback() {
    use crate::fiber::network::LocalInfoKind;
    use fiber_store::StorageBackend;
    use fiber_types::schema::{BROADCAST_MESSAGE_PREFIX, BROADCAST_MESSAGE_TIMESTAMP_PREFIX};

    init_tracing();
    let node = NetworkNode::new_with_node_name("fallback-na-cache-node").await;

    // Seed the store with a NodeAnnouncement 65s in the future (beyond the 60s gossip
    // drift ceiling), so the next announcement falls back to current wall-clock time.
    let far_future_ts = now_timestamp_as_millis_u64().saturating_add(65_000);
    let far_future_announcement = NodeAnnouncement::new_signed(
        Default::default(),
        FeatureVector::default(),
        node.listening_addrs.clone(),
        &node.private_key,
        crate::fiber::network::get_chain_hash(),
        far_future_ts,
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    node.store.save_node_announcement(far_future_announcement);

    // Trigger generation while `prev_timestamp` is beyond the drift ceiling.
    node.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::UpdateFeatures(FeatureVector::default()),
        ))
        .expect("network actor alive");
    // Synchronize three times with NetworkActor's FIFO mailbox:
    // 1. UpdateFeatures clears the cache and self-enqueues BroadcastLocalInfo.
    // 2. BroadcastLocalInfo runs get_or_create_new_node_announcement_message() against
    //    `far_future_announcement` and self-enqueues BroadcastMessages.
    // 3. BroadcastMessages forwards the fallback announcement to GossipActor.
    for _ in 0..3 {
        let _ = ractor::call!(node.network_actor, |reply| {
            NetworkActorMessage::new_command(PublicNetworkCommand::NodeInfo((), reply))
        })
        .expect("network actor alive");
    }
    assert_eq!(
        node.store
            .get_latest_node_announcement_timestamp(&node.pubkey),
        Some(far_future_ts),
        "far_future_announcement should still be the stored row after drift fallback"
    );
    let after_fallback_ts = now_timestamp_as_millis_u64();

    // Simulate the clock having caught up past the prior announcement by clearing both
    // broadcast message and timestamp index rows, then saving a row at `after_fallback_ts`.
    // If the fallback announcement (timestamp <= after_fallback_ts) had been cached for
    // 1 hour, BroadcastLocalInfo would keep returning it and the store timestamp would
    // never advance past `after_fallback_ts`.
    for prefix in [BROADCAST_MESSAGE_PREFIX, BROADCAST_MESSAGE_TIMESTAMP_PREFIX] {
        for (key, _) in node.store.prefix_iterator(vec![prefix]) {
            node.store.delete(key);
        }
    }
    let caught_up_announcement = NodeAnnouncement::new_signed(
        Default::default(),
        FeatureVector::default(),
        node.listening_addrs.clone(),
        &node.private_key,
        crate::fiber::network::get_chain_hash(),
        after_fallback_ts,
        0,
        Default::default(),
        env!("CARGO_PKG_VERSION").to_string(),
    );
    node.store.save_node_announcement(caught_up_announcement);
    assert_eq!(
        node.store
            .get_latest_node_announcement_timestamp(&node.pubkey),
        Some(after_fallback_ts),
        "store timestamp should be reset to after_fallback_ts"
    );

    tokio::time::sleep(tokio::time::Duration::from_millis(5)).await;
    node.network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::BroadcastLocalInfo(LocalInfoKind::NodeAnnouncement),
        ))
        .expect("network actor alive");

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(2);
    loop {
        if let Some(latest_ts) = node
            .store
            .get_latest_node_announcement_timestamp(&node.pubkey)
        {
            if latest_ts > after_fallback_ts && latest_ts < far_future_ts {
                break;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "BroadcastLocalInfo returned stale cached fallback instead of advancing past {after_fallback_ts}"
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
    }
}
