#![cfg(not(target_arch = "wasm32"))]
use crate::fiber::channel::{
    ChannelActorMessage, ChannelActorStateStore, ChannelCommand, ChannelCommandWithId,
    RemoveTlcCommand,
};
use crate::fiber::config::{
    DEFAULT_FINAL_TLC_EXPIRY_DELTA, DEFAULT_TLC_EXPIRY_DELTA, MIN_TLC_EXPIRY_DELTA,
};
use crate::fiber::delivery::{
    DeliveryDecision, HostedDeliveryPort, PaymentOutcomeDecision, PaymentOutcomeRequest,
    SettledPaymentOutcome, TrampolineForwardingRequest,
};
use crate::fiber::graph::*;
use crate::fiber::network::{
    BufferedTrampolineUpstreamStatus, DebugEvent, FiberActorCommand, NetworkActorMessage,
    PublicNetworkCommand, SendOnionPacketCommand,
};
use crate::fiber::payment::SendPaymentCommand;
use crate::fiber::tests::create_test_channel_state_with_tlc;
use crate::fiber::types::{TrampolineHopPayload, TrampolineOnionPacket};
use crate::fiber::{FeatureVector, PaymentStatus, Privkey, Pubkey};
use crate::gen_rand_fiber_public_key;
use crate::gen_rand_secp256k1_keypair_tuple;
use crate::invoice::{Currency, InvoiceBuilder, InvoiceStore, PreimageStore};
use crate::tests::test_utils::*;
use crate::tests::TestCommand;
use crate::{
    create_channel_with_nodes, gen_rand_fiber_private_key, gen_rand_sha256_hash,
    now_timestamp_as_millis_u64, ChannelParameters, NetworkServiceEvent, HUGE_CKB_AMOUNT,
    MIN_RESERVED_CKB,
};
use fiber_types::Hash256;
use fiber_types::{
    AddTlcCommand, AppliedFlags, CommitmentNumbers, CurrentPaymentHopData, HashAlgorithm,
    InboundTlcStatus, PaymentHopData, PeeledPaymentOnionPacket, PrevTlcInfo, RemoveTlcFulfill,
    RemoveTlcReason, RetryableTlcOperation, TLCId, TlcErr, TlcErrPacket, TlcErrorCode, TlcInfo,
    TlcStatus,
};
use ractor::{call, ActorRef, RpcReplyPort};
use rand::Rng;
use secp256k1::SECP256K1;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{oneshot, Notify};
use tracing::{debug, error};

async fn set_test_trampoline_settlement_paused(node: &NetworkNode, paused: bool) {
    call!(node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::Test(
            TestCommand::SetTrampolineSettlementPaused(paused, reply),
        ))
    })
    .expect("network actor alive");
}

#[test]
fn test_trampoline_forwarding_request_preserves_dispatch_context() {
    let payment_hash = gen_rand_sha256_hash();
    let next_node_id = gen_rand_fiber_public_key();
    let previous_tlc =
        PrevTlcInfo::new_with_shared_secret(gen_rand_sha256_hash(), 42, 100, [7u8; 32]);
    let remaining_trampoline_onion = vec![1, 2, 3];
    let max_outgoing_tlc_expiry = now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA;

    let payment_data = TrampolineForwardingRequest {
        payment_hash,
        next_node_id,
        amount_to_forward: 1_000,
        hash_algorithm: HashAlgorithm::Sha256,
        build_max_fee_amount: 100,
        tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
        tlc_expiry_limit: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
        max_parts: Some(2),
        udt_type_script: None,
        remaining_trampoline_onion: remaining_trampoline_onion.clone(),
        previous_tlc,
        max_outgoing_tlc_expiry,
    }
    .into_send_payment_data()
    .expect("valid trampoline forwarding request");

    assert_eq!(payment_data.payment_hash, payment_hash);
    assert_eq!(payment_data.target_pubkey, next_node_id);
    assert_eq!(payment_data.amount, 1_000);
    assert_eq!(payment_data.max_fee_amount, Some(100));
    assert_eq!(payment_data.max_parts, Some(2));
    assert!(payment_data.allow_mpp);

    let context = payment_data.trampoline_context.expect("trampoline context");
    assert_eq!(
        context.remaining_trampoline_onion,
        remaining_trampoline_onion
    );
    assert_eq!(context.previous_tlcs, vec![previous_tlc]);
    assert_eq!(context.hash_algorithm, HashAlgorithm::Sha256);
    assert_eq!(
        context.max_outgoing_tlc_expiry,
        Some(max_outgoing_tlc_expiry)
    );
}

fn buffered_dispatch_test_request(
    payment_hash: Hash256,
    channel_id: Hash256,
) -> TrampolineForwardingRequest {
    TrampolineForwardingRequest {
        payment_hash,
        next_node_id: gen_rand_fiber_public_key(),
        amount_to_forward: 1_000,
        hash_algorithm: HashAlgorithm::CkbHash,
        build_max_fee_amount: 100,
        tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
        tlc_expiry_limit: DEFAULT_FINAL_TLC_EXPIRY_DELTA * 2,
        max_parts: None,
        udt_type_script: None,
        remaining_trampoline_onion: Vec::new(),
        previous_tlc: PrevTlcInfo::new_with_shared_secret(channel_id, 7, 0, [7; 32]),
        max_outgoing_tlc_expiry: now_timestamp_as_millis_u64() + DEFAULT_FINAL_TLC_EXPIRY_DELTA * 2,
    }
}

#[tokio::test]
async fn test_buffered_trampoline_inspection_rejects_closed_upstream() {
    init_tracing();
    let (mut nodes, _) = create_n_nodes_network_with_params(&[], 2, None).await;
    let mut node = nodes.remove(0);
    let payment_hash = gen_rand_sha256_hash();
    let channel_id = gen_rand_sha256_hash();
    let mut channel = create_test_channel_state_with_tlc(channel_id, 7, 1_000, payment_hash, None);
    channel
        .tlc_state
        .get_mut(&TLCId::Received(7))
        .unwrap()
        .expiry = now_timestamp_as_millis_u64() + DEFAULT_FINAL_TLC_EXPIRY_DELTA * 3;
    channel.state = fiber_types::ChannelState::Closed(fiber_types::CloseFlags::empty());
    node.store.insert_channel_actor_state_for_test(channel);
    let request = buffered_dispatch_test_request(payment_hash, channel_id);

    let status = call!(node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::InspectBufferedTrampolineUpstream {
            request,
            reply,
        })
    })
    .unwrap();
    assert_eq!(status, BufferedTrampolineUpstreamStatus::Removed);
    node.stop().await;
    nodes[0].stop().await;
}

#[tokio::test]
async fn test_buffered_trampoline_dispatch_rechecks_removed_upstream() {
    init_tracing();
    let (mut nodes, _) = create_n_nodes_network_with_params(&[], 2, None).await;
    let mut node = nodes.remove(0);
    let payment_hash = gen_rand_sha256_hash();
    let channel_id = gen_rand_sha256_hash();
    let mut channel = create_test_channel_state_with_tlc(channel_id, 7, 1_000, payment_hash, None);
    channel
        .tlc_state
        .get_mut(&TLCId::Received(7))
        .unwrap()
        .expiry = now_timestamp_as_millis_u64() + DEFAULT_FINAL_TLC_EXPIRY_DELTA * 3;
    node.store
        .insert_channel_actor_state_for_test(channel.clone());
    let request = buffered_dispatch_test_request(payment_hash, channel_id);
    let payment_data = request.clone().into_send_payment_data();
    assert!(payment_data.is_ok(), "{payment_data:?}");
    let status = call!(node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::InspectBufferedTrampolineUpstream {
            request: request.clone(),
            reply,
        })
    })
    .unwrap();
    assert_eq!(status, BufferedTrampolineUpstreamStatus::Pending);

    channel
        .tlc_state
        .get_mut(&TLCId::Received(7))
        .unwrap()
        .removed_reason = Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
        TlcErr::new(TlcErrorCode::TemporaryNodeFailure),
        &[7; 32],
    )));
    node.store.insert_channel_actor_state(channel);
    let result = call!(node.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::DispatchBufferedTrampoline {
            request: request.clone(),
            reply,
        })
    })
    .unwrap();
    assert!(
        matches!(
            &result,
            Err(crate::fiber::delivery::DeliveryDispatchError::Permanent { reason, .. })
                if reason.contains("upstream TLC")
        ),
        "{result:?}"
    );
    assert!(node
        .store
        .get_payment_session(request.hosted_session_key())
        .is_none());
    node.stop().await;
    nodes[0].stop().await;
}

async fn send_manual_trampoline_final_keysend_tlc(
    node_a: &NetworkNode,
    node_b: &NetworkNode,
    channel_id: Hash256,
    actual_amount: u128,
    final_amount: u128,
    add_tlc_expiry: u64,
    final_tlc_expiry_delta: u64,
) -> Hash256 {
    let payment_preimage = gen_rand_sha256_hash();
    let hash_algorithm = HashAlgorithm::Sha256;
    let payment_hash: Hash256 = hash_algorithm.hash(payment_preimage).into();

    let trampoline_onion = TrampolineOnionPacket::create(
        Privkey::from_slice(&[2u8; 32]),
        vec![node_b.get_public_key()],
        vec![TrampolineHopPayload::Final {
            final_amount,
            final_tlc_expiry_delta,
            payment_preimage: Some(payment_preimage),
            custom_records: None,
        }],
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create trampoline onion")
    .into_bytes();

    let mut final_hop = PaymentHopData {
        amount: actual_amount,
        expiry: add_tlc_expiry,
        hash_algorithm,
        ..Default::default()
    };
    final_hop.set_trampoline_onion(trampoline_onion);

    let packet = PeeledPaymentOnionPacket::create(
        gen_rand_fiber_private_key(),
        vec![
            PaymentHopData {
                amount: actual_amount,
                expiry: add_tlc_expiry,
                hash_algorithm,
                next_hop: Some(node_b.get_public_key()),
                ..Default::default()
            },
            final_hop,
        ],
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create payment onion packet");

    call!(node_a.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id,
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount: actual_amount,
                        payment_hash,
                        attempt_id: None,
                        expiry: add_tlc_expiry,
                        hash_algorithm,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("node_a alive")
    .expect("source add tlc should be accepted");

    payment_hash
}

async fn expect_add_tlc_failed(
    node: &mut NetworkNode,
    payment_hash: Hash256,
    expected_error: TlcErrorCode,
) {
    let rejected = tokio::time::timeout(
        Duration::from_secs(5),
        node.expect_event(|event| match event {
            NetworkServiceEvent::DebugEvent(DebugEvent::AddTlcFailed(_, hash, err)) => {
                assert_eq!(hash, &payment_hash);
                assert_eq!(err.error_code, expected_error);
                true
            }
            _ => false,
        }),
    )
    .await;

    assert!(
        rejected.is_ok(),
        "malicious trampoline final TLC was accepted: {payment_hash:?}"
    );
}

#[tokio::test]
async fn test_trampoline_routing_basic() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // A cannot find a route to C from gossip graph; B can forward to C using its direct channel.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // ================================================================
    // Create an invoice on C.
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    node_a.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_with_sync_disabled_on_sender() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // D is an extra node to verify A's gossip messages are not propagated.
    // A disables gossip sync but should still route to B using its direct channel.
    let nodes = NetworkNode::new_n_interconnected_nodes_with_config(4, |i| {
        let mut builder = NetworkNodeConfigBuilder::new()
            .node_name(Some(format!("node-{}", i)))
            .base_dir_prefix(&format!("test-fnn-node-{}-", i));
        if i == 0 {
            builder = builder.fiber_config_updater(|config| {
                config.sync_network_graph = Some(false);
            });
        }
        builder.build()
    })
    .await;

    let [mut node_a, mut node_b, mut node_c, node_d] = nodes.try_into().expect("4 nodes");

    let (channel_id, _funding_tx_hash) = establish_channel_between_nodes(
        &mut node_a,
        &mut node_b,
        ChannelParameters {
            public: true,
            node_a_funding_amount: MIN_RESERVED_CKB + 100000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    establish_channel_between_nodes(
        &mut node_b,
        &mut node_c,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 100000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    wait_until_async_timeout(|| async { !node_a.get_network_graph_channels().await.is_empty() })
        .await;

    let channel_outpoint = node_a
        .get_channel_outpoint(&channel_id)
        .expect("channel outpoint");
    let node_a_pubkey = node_a.get_public_key();

    // Verify other nodes do not receive A's gossip messages (node announcement/channel updates)
    // within a short window.
    for _ in 0..20 {
        assert!(
            node_c
                .get_network_graph_node(&node_a_pubkey)
                .await
                .is_none(),
            "node_c should not receive node announcement from node_a"
        );
        assert!(
            node_d
                .get_network_graph_node(&node_a_pubkey)
                .await
                .is_none(),
            "node_d should not receive node announcement from node_a"
        );
        assert!(
            node_c
                .get_network_graph_channel(&channel_outpoint)
                .await
                .is_none(),
            "node_c should not receive channel announcement/update from node_a"
        );
        assert!(
            node_d
                .get_network_graph_channel(&channel_outpoint)
                .await
                .is_none(),
            "node_d should not receive channel announcement/update from node_a"
        );
        tokio::time::sleep(tokio::time::Duration::from_millis(200)).await;
    }

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(500),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    node_a.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_udt_private_last_will_success() {
    init_tracing();

    use ckb_types::packed::Script;
    use ckb_types::prelude::*;

    // A --(CKB)--> B --(UDT)--> C --(CKB)--> D
    //                      \--(UDT private)--> D
    let udt_script = Script::new_builder().args([1u8; 53].pack()).build();

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    funding_udt_type_script: Some(udt_script.clone()),
                    ..Default::default()
                },
            ),
            (
                (2, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (2, 3),
                ChannelParameters {
                    public: false,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    funding_udt_type_script: Some(udt_script.clone()),
                    ..Default::default()
                },
            ),
        ],
        4,
        None,
    )
    .await;

    let [_node_a, node_b, node_c, node_d] = nodes.try_into().expect("4 nodes");

    // Ensure B learns C supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_b, &node_c).await;

    let amount: u128 = 1000;

    // send_payment(B, C, UDT) -> success
    let preimage_bc = gen_rand_sha256_hash();
    let invoice_bc = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage_bc)
        .hash_algorithm(HashAlgorithm::Sha256)
        .udt_type_script(udt_script.clone())
        .payee_pub_key(node_c.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build invoice");
    node_c.insert_invoice(invoice_bc.clone(), Some(preimage_bc));
    node_b
        .assert_send_payment_success(SendPaymentCommand {
            invoice: Some(invoice_bc.to_string()),
            udt_type_script: Some(udt_script.clone()),
            max_fee_amount: Some(5_000),
            ..Default::default()
        })
        .await;

    // send_payment(C, D, UDT) -> success
    let preimage_cd = gen_rand_sha256_hash();
    let invoice_cd = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage_cd)
        .hash_algorithm(HashAlgorithm::Sha256)
        .udt_type_script(udt_script.clone())
        .payee_pub_key(node_d.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_d.private_key.0))
        .expect("build invoice");
    node_d.insert_invoice(invoice_cd.clone(), Some(preimage_cd));
    node_c
        .assert_send_payment_success(SendPaymentCommand {
            invoice: Some(invoice_cd.to_string()),
            udt_type_script: Some(udt_script.clone()),
            max_fee_amount: Some(5_000),
            ..Default::default()
        })
        .await;

    // send_payment(B, D, trampoline_hops=[C], UDT) -> success
    let preimage_bd = gen_rand_sha256_hash();
    let invoice_bd = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage_bd)
        .hash_algorithm(HashAlgorithm::Sha256)
        .udt_type_script(udt_script.clone())
        .payee_pub_key(node_d.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_d.private_key.0))
        .expect("build invoice");
    node_d.insert_invoice(invoice_bd.clone(), Some(preimage_bd));

    let res = node_b
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_bd.to_string()),
            udt_type_script: Some(udt_script.clone()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_c.get_public_key()]),
            ..Default::default()
        })
        .await;
    let payment_hash = res.unwrap().payment_hash;
    node_b.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_udt_to_ckb_private_last_hop_no_path() {
    init_tracing();

    use ckb_types::packed::Script;
    use ckb_types::prelude::*;

    // A --(UDT)--> B --(UDT)--> C --(CKB private)--> D
    // A uses C as trampoline hop but cannot pay D in UDT.
    let udt_script = Script::new_builder().args([2u8; 53].pack()).build();

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    funding_udt_type_script: Some(udt_script.clone()),
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    funding_udt_type_script: Some(udt_script.clone()),
                    ..Default::default()
                },
            ),
            (
                (2, 3),
                ChannelParameters {
                    public: false,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
        ],
        4,
        None,
    )
    .await;

    let [node_a, _node_b, node_c, node_d] = nodes.try_into().expect("4 nodes");

    // Ensure A learns C supports trampoline routing and has public path to C.
    wait_until_node_supports_trampoline_routing(&node_a, &node_c).await;
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;

    let amount: u128 = 1000;
    let preimage_ad = gen_rand_sha256_hash();
    let invoice_ad = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage_ad)
        .hash_algorithm(HashAlgorithm::Sha256)
        .udt_type_script(udt_script.clone())
        .payee_pub_key(node_d.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_d.private_key.0))
        .expect("build invoice");
    node_d.insert_invoice(invoice_ad.clone(), Some(preimage_ad));

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_ad.to_string()),
            udt_type_script: Some(udt_script.clone()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_c.get_public_key()]),
            ..Default::default()
        })
        .await;

    let payment_hash = res.unwrap().payment_hash;
    node_a.wait_until_failed(payment_hash).await;
    let res = node_a.get_payment_result(payment_hash).await;
    error!("Payment failed as expected: {:?}", res.failed_error);
    assert_eq!(
        res.failed_error.unwrap(),
        "TemporaryNodeFailure".to_string()
    );
}

#[tokio::test]
async fn test_one_way_channel_rejects_reverse_payment() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[(
            (0, 1),
            ChannelParameters {
                public: false,
                one_way: true,
                node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                node_b_funding_amount: MIN_RESERVED_CKB + 100000,
                ..Default::default()
            },
        )],
        2,
        None,
    )
    .await;
    let [node_a, node_b] = nodes.try_into().expect("2 nodes");

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_a.gen_basic_invoice(amount);

    let res = node_b
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            ..Default::default()
        })
        .await;
    assert!(res.is_err());
    let error = res.err().unwrap();
    assert!(error.contains("Failed to build route"));

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_b.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;
    node_a.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_keysend_success() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // A cannot find a route to C from gossip graph; B can forward to C using its direct channel.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    let amount: u128 = 1000;
    let res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_c.pubkey),
            amount: Some(amount),
            keysend: Some(true),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_a.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_keysend_when_trampoline_use_default_fee() {
    init_tracing();

    // A --(public)--> B --(public)--> C --(private, expensive)--> D
    // A -> D with trampoline [C]. C forwards to D.
    // the payment should succeed with sufficient max_fee_amount.
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (2, 3),
                ChannelParameters {
                    public: false,
                    node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
        ],
        4,
        None,
    )
    .await;

    let [node_a, node_b, node_c, node_d] = nodes.try_into().expect("4 nodes");

    // Record initial balances for first payment test
    let node_a_initial_1 = node_a.get_local_balance_from_channel(channels[0]);
    let node_b_initial_1_a_side = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_initial_1_c_side = node_b.get_local_balance_from_channel(channels[1]);
    let node_c_initial_1_b_side = node_c.get_local_balance_from_channel(channels[1]);
    let node_c_initial_1_d_side = node_c.get_local_balance_from_channel(channels[2]);
    let node_d_initial_1 = node_d.get_local_balance_from_channel(channels[2]);

    // will success with default fee calculation
    let amount: u128 = 1000;
    let res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_d.pubkey),
            amount: Some(amount),
            keysend: Some(true),
            max_fee_amount: None, // no max fee amount specified
            trampoline_hops: Some(vec![node_c.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let response_1 = res.unwrap();
    let payment_hash = response_1.payment_hash;
    debug!("Payment 1 response fee: {}", response_1.fee);
    node_a.wait_until_payment_finished(payment_hash).await;

    // Verify balances after first payment (default fee calculation)
    let node_a_final_1 = node_a.get_local_balance_from_channel(channels[0]);
    let node_a_paid_1 = node_a_initial_1 - node_a_final_1;
    let actual_fee_1 = node_a_paid_1 - amount;
    debug!(
        "Payment 1: Node A paid: {} (amount: {}, fee: {})",
        node_a_paid_1, amount, actual_fee_1
    );
    assert_eq!(
        node_a_paid_1,
        amount + actual_fee_1,
        "Node A should pay amount + fee"
    );
    assert_eq!(
        response_1.fee, actual_fee_1,
        "Response fee should match actual fee paid"
    );

    let node_d_final_1 = node_d.get_local_balance_from_channel(channels[2]);
    let node_d_received_1 = node_d_final_1 - node_d_initial_1;
    debug!("Payment 1: Node D received: {}", node_d_received_1);
    assert_eq!(
        node_d_received_1, amount,
        "Node D should receive exactly the amount"
    );

    // Node B's balance changes (A->B channel)
    let node_b_final_1_a_side = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_received_from_a_1 = node_b_final_1_a_side - node_b_initial_1_a_side;

    // Node B's balance changes (B->C channel)
    let node_b_final_1_c_side = node_b.get_local_balance_from_channel(channels[1]);
    let node_b_paid_to_c_1 = node_b_initial_1_c_side - node_b_final_1_c_side;

    // Node B's net gain (forwarding fee earned)
    let node_b_net_gain_1 = node_b_received_from_a_1 - node_b_paid_to_c_1;
    debug!(
        "Payment 1: Node B net gain: {} (received: {}, paid: {})",
        node_b_net_gain_1, node_b_received_from_a_1, node_b_paid_to_c_1
    );
    assert!(node_b_net_gain_1 > 0, "Node B should earn forwarding fee");

    // Node C's balance changes (B->C channel)
    let node_c_final_1_b_side = node_c.get_local_balance_from_channel(channels[1]);
    let node_c_received_from_b_1 = node_c_final_1_b_side - node_c_initial_1_b_side;

    // Node C's balance changes (C->D channel)
    let node_c_final_1_d_side = node_c.get_local_balance_from_channel(channels[2]);
    let node_c_paid_to_d_1 = node_c_initial_1_d_side - node_c_final_1_d_side;

    // Node C's net gain (trampoline service fee + forwarding fee)
    let node_c_net_gain_1 = node_c_received_from_b_1 - node_c_paid_to_d_1;
    debug!(
        "Payment 1: Node C net gain: {} (received: {}, paid: {})",
        node_c_net_gain_1, node_c_received_from_b_1, node_c_paid_to_d_1
    );
    assert!(
        node_c_net_gain_1 > 0,
        "Node C should earn trampoline service fee"
    );

    // Record initial balances for second payment test
    let node_a_initial_2 = node_a_final_1;
    let node_b_initial_2_a_side = node_b_final_1_a_side;
    let node_b_initial_2_c_side = node_b_final_1_c_side;
    let node_c_initial_2_b_side = node_c_final_1_b_side;
    let node_c_initial_2_d_side = node_c_final_1_d_side;
    let node_d_initial_2 = node_d_final_1;

    // will success with sufficient max_fee_amount
    let amount: u128 = 1000;
    let res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_d.pubkey),
            amount: Some(amount),
            keysend: Some(true),
            max_fee_amount: Some(2000),
            trampoline_hops: Some(vec![node_c.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let response_2 = res.unwrap();
    let payment_hash = response_2.payment_hash;
    debug!("Payment 2 response fee: {}", response_2.fee);
    node_a.wait_until_payment_finished(payment_hash).await;

    // Verify balances after second payment (with max_fee_amount = 2000)
    let node_a_final_2 = node_a.get_local_balance_from_channel(channels[0]);
    let node_a_paid_2 = node_a_initial_2 - node_a_final_2;
    let actual_fee_2 = node_a_paid_2 - amount;
    debug!(
        "Payment 2: Node A paid: {} (amount: {}, fee: {})",
        node_a_paid_2, amount, actual_fee_2
    );
    assert_eq!(
        node_a_paid_2,
        amount + actual_fee_2,
        "Node A should pay amount + fee"
    );
    assert_eq!(
        response_2.fee, actual_fee_2,
        "Response fee should match actual fee paid"
    );

    let node_d_final_2 = node_d.get_local_balance_from_channel(channels[2]);
    let node_d_received_2 = node_d_final_2 - node_d_initial_2;
    debug!("Payment 2: Node D received: {}", node_d_received_2);
    assert_eq!(
        node_d_received_2, amount,
        "Node D should receive exactly the amount"
    );

    // Node B's balance changes (A->B channel)
    let node_b_final_2_a_side = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_received_from_a_2 = node_b_final_2_a_side - node_b_initial_2_a_side;

    // Node B's balance changes (B->C channel)
    let node_b_final_2_c_side = node_b.get_local_balance_from_channel(channels[1]);
    let node_b_paid_to_c_2 = node_b_initial_2_c_side - node_b_final_2_c_side;

    // Node B's net gain (forwarding fee earned)
    let node_b_net_gain_2 = node_b_received_from_a_2 - node_b_paid_to_c_2;
    debug!(
        "Payment 2: Node B net gain: {} (received: {}, paid: {})",
        node_b_net_gain_2, node_b_received_from_a_2, node_b_paid_to_c_2
    );
    assert!(node_b_net_gain_2 > 0, "Node B should earn forwarding fee");

    // Node C's balance changes (B->C channel)
    let node_c_final_2_b_side = node_c.get_local_balance_from_channel(channels[1]);
    let node_c_received_from_b_2 = node_c_final_2_b_side - node_c_initial_2_b_side;

    // Node C's balance changes (C->D channel)
    let node_c_final_2_d_side = node_c.get_local_balance_from_channel(channels[2]);
    let node_c_paid_to_d_2 = node_c_initial_2_d_side - node_c_final_2_d_side;

    // Node C's net gain (trampoline service fee + forwarding fee)
    let node_c_net_gain_2 = node_c_received_from_b_2 - node_c_paid_to_d_2;
    debug!(
        "Payment 2: Node C net gain: {} (received: {}, paid: {})",
        node_c_net_gain_2, node_c_received_from_b_2, node_c_paid_to_d_2
    );
    assert!(
        node_c_net_gain_2 > 0,
        "Node C should earn trampoline service fee"
    );
}

#[tokio::test]
async fn test_trampoline_routing_multi_trampoline_hops_keysend_success() {
    init_tracing();

    // A --(public)--> T1 --(public)--> T2 --(private)--> C
    // A cannot find a route to C from gossip graph; chained trampolines can forward.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        4,
    )
    .await;

    let [node_a, node_t1, node_t2, node_c] = nodes.try_into().expect("4 nodes");

    // Ensure A knows the first trampoline supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;

    // Ensure A learns enough public channels to reach the first trampoline.
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;

    let amount: u128 = 1000;
    let res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_c.pubkey),
            amount: Some(amount),
            keysend: Some(true),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_a.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_private_last_hop_payment_success() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // A cannot find a route to C from gossip graph; B can forward to C using its direct channel.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // Create an invoice on C.
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    // Without explicit trampoline hops, routing should fail.
    let res = node_a
        .assert_send_payment_failure(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            ..Default::default()
        })
        .await;
    eprintln!("payment failure reason: {}", res);
    assert!(res.contains("Failed to build route"));

    // ================================================================
    // With explicit trampoline hops, routing should succeed.
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    node_a
        .assert_send_payment_success(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;

    // ================================================================
    // Disable trampoline capability on B, then routing should fail.
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    // disable trampoline capability on B.
    let mut features = FeatureVector::default();
    features.unset_trampoline_routing_required();
    node_b.update_node_features(features).await;

    // Wait until A learns B does not supports trampoline routing.
    for _ in 0..50 {
        let ok = node_a
            .get_network_nodes()
            .await
            .into_iter()
            .find(|n| n.node_id == node_b.get_public_key())
            .is_some_and(|n| !n.features.supports_trampoline_routing());
        if ok {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(1000)).await;
    }

    let payment_hash = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(payment_hash.is_err());
    let error = payment_hash.err().unwrap();
    assert!(error.contains("Failed to build route"));
}

#[tokio::test]
async fn test_trampoline_routing_with_two_networks() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;

    let [node_a, mut node_b] = nodes.try_into().expect("3 nodes");

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;

    let [mut node_d, _node_e, node_f] = nodes.try_into().expect("3 nodes");

    // no direct connection between node_b and node_d
    // ---------------------------------------------------------------
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_f.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_a.wait_until_failed(res.unwrap().payment_hash).await;
    // ---------------------------------------------------------------

    // now create a private channel for node_c and node_d
    node_b.connect_to(&mut node_d).await;

    // this channel's funding tx needs to be known by node_b's chain actor for ChannelAnnouncement verification
    // but here we haven't synced the funding tx to node_b, so we skip the gossip part in this test.
    let _res = create_channel_with_nodes(
        &mut node_b,
        &mut node_d,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_f.gen_basic_invoice(amount);

    let res = node_b
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_d.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_b.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_multi_trampoline_hops() {
    init_tracing();

    // A --(public)--> T1 --(public)--> T2 --(private)--> C
    // A cannot find a route to C from gossip graph; chained trampolines can forward.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        4,
    )
    .await;

    let [node_a, node_t1, node_t2, node_c] = nodes.try_into().expect("4 nodes");

    // Wait until A learns T1 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;

    // Wait until A learns enough public channels to reach the first trampoline.
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_a.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_four_private_trampoline_hops_payment_success() {
    init_tracing();

    // A --(public)--> T1 --(private)--> T2 --(private)--> T3 --(private)--> T4 --(private)--> C
    // A only needs a route to the first trampoline. The remaining hops are forwarded via private
    // channels using the trampoline onion.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
            ((3, 4), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
            ((4, 5), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        6,
    )
    .await;

    let [node_a, node_t1, node_t2, node_t3, node_t4, node_c] = nodes.try_into().expect("6 nodes");

    // Wait until A learns T1 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;

    // Wait until A learns enough public channels to reach the first trampoline.
    wait_until_node_has_public_channels_at_least(&node_a, 1).await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(100_000),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![
                node_t1.get_public_key(),
                node_t2.get_public_key(),
                node_t3.get_public_key(),
                node_t4.get_public_key(),
            ]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_a.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_max_trampoline_hops_success() {
    init_tracing();

    // MAX_TRAMPOLINE_HOPS_LIMIT is 5.
    // Topology forces trampoline routing (final hop is private), and forces each trampoline
    // forwarding step to run path finding over a public multi-hop sub-path.
    //
    // A --(public)--> T1 --(public)--> X12 --(public)--> T2 --(public)--> X23 --(public)--> T3
    //  --(public)--> X34 --(public)--> T4 --(public)--> X45 --(public)--> T5 --(private)--> C
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((3, 4), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((4, 5), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((5, 6), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((6, 7), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((7, 8), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((8, 9), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((9, 10), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        11,
    )
    .await;

    let [node_a, node_t1, node_x12, node_t2, node_x23, node_t3, node_x34, node_t4, node_x45, node_t5, node_c] =
        nodes.try_into().expect("11 nodes");

    // Ensure A knows all trampoline hops support trampoline routing.
    for hop in [&node_t1, &node_t2, &node_t3, &node_t4, &node_t5] {
        wait_until_node_supports_trampoline_routing(&node_a, hop).await;
    }

    // Ensure each forwarding trampoline has the public graph needed to route to the next hop.
    wait_until_graph_channel_updates_along_path(&node_a, &[&node_a, &node_t1]).await;
    wait_until_graph_channel_updates_along_path(&node_t1, &[&node_t1, &node_x12, &node_t2]).await;
    wait_until_graph_channel_updates_along_path(&node_t2, &[&node_t2, &node_x23, &node_t3]).await;
    wait_until_graph_channel_updates_along_path(&node_t3, &[&node_t3, &node_x34, &node_t4]).await;
    wait_until_graph_channel_updates_along_path(&node_t4, &[&node_t4, &node_x45, &node_t5]).await;

    // Trampoline forwarding will call into routing/path finding.
    reset_find_path_call_count_for_tests();

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![
                node_t1.get_public_key(),
                node_t2.get_public_key(),
                node_t3.get_public_key(),
                node_t4.get_public_key(),
                node_t5.get_public_key(),
            ]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    node_a.wait_until_success(res.unwrap().payment_hash).await;

    // At minimum: payer builds route to first trampoline (1) + each trampoline forwards (5).
    let calls = find_path_call_count_for_tests();
    assert!(
        calls >= 6,
        "expected at least 6 path-find calls (payer + 5 trampolines), got {calls}"
    );
}

#[tokio::test]
async fn test_trampoline_single_hop_long_public_path() {
    init_tracing();

    // Only the last hop is private; all prior channels are public.
    // Use a longer public prefix than `test_trampoline_routing_single_trampoline_hop_succeeds_with_public_prefix_path`.
    //
    // A --(public)--> T1 --(public)--> X12 --(public)--> T2 --(public)--> X23 --(public)--> T3
    //  --(public)--> X34 --(public)--> T4 --(public)--> X45 --(public)--> T5 --(private)--> C
    //
    // We should only need to specify a single trampoline hop: [T5].
    // Important: keep `max_fee_amount` reasonable; in trampoline routing it also contributes to
    // the amount sent to the first trampoline (forwarding fee budget).
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((1, 2), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((2, 3), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((3, 4), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((4, 5), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((5, 6), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((6, 7), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((7, 8), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((8, 9), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), true),
            ((9, 10), (HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT), false),
        ],
        11,
    )
    .await;

    let [node_a, node_t1, node_x12, node_t2, node_x23, node_t3, node_x34, node_t4, node_x45, node_t5, node_c] =
        nodes.try_into().expect("11 nodes");

    // Capture initial balances for all nodes
    let all_nodes = [
        &node_a, &node_t1, &node_x12, &node_t2, &node_x23, &node_t3, &node_x34, &node_t4,
        &node_x45, &node_t5, &node_c,
    ];
    let balances_before = capture_balances(&all_nodes, &channels);

    // Ensure A knows T5 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t5).await;

    // Ensure A has the public graph needed to route to T5.
    wait_until_graph_channel_updates_along_directed_path(
        &node_a,
        &[
            &node_a, &node_t1, &node_x12, &node_t2, &node_x23, &node_t3, &node_x34, &node_t4,
            &node_x45, &node_t5,
        ],
    )
    .await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(100_000),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![node_t5.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let response = res.unwrap();
    let payment_hash = response.payment_hash;

    node_a.wait_until_payment_finished(payment_hash).await;

    // Capture balances after payment and calculate changes
    let balances_after = capture_balances(&all_nodes, &channels);
    let balance_changes = calculate_balance_changes(&balances_before, &balances_after);

    // Verify balance changes
    debug!("Balance changes for all nodes:");
    for (idx, (node, changes)) in all_nodes.iter().zip(balance_changes.iter()).enumerate() {
        debug!(
            "  Node {}: pubkey={:?}, changes={:?}",
            idx,
            node.get_public_key(),
            changes
        );
    }

    // Node A (sender) should have paid amount + fee
    let node_a_total_paid: i128 = balance_changes[0]
        .iter()
        .filter(|&&c| c < 0)
        .sum::<i128>()
        .abs();
    debug!("Node A total paid: {}", node_a_total_paid);
    assert_eq!(
        node_a_total_paid as u128,
        amount + response.fee,
        "Node A should pay amount + fee"
    );

    // Node C (receiver) should have received exactly the amount
    let node_c_total_received: i128 = balance_changes[10].iter().filter(|&&c| c > 0).sum();
    debug!("Node C total received: {}", node_c_total_received);
    assert_eq!(
        node_c_total_received as u128, amount,
        "Node C should receive exactly the amount"
    );

    // All intermediate nodes should have earned fees (net positive or zero)
    for (idx, changes) in balance_changes.iter().enumerate().skip(1).take(9) {
        let net_change: i128 = changes.iter().sum();
        debug!("Node {} net change: {}", idx, net_change);
        assert!(
            net_change >= 0,
            "Intermediate node {} should not lose money",
            idx
        );
    }
}

#[tokio::test]
async fn test_trampoline_routing_four_hops_with_public_paths_between_trampolines() {
    init_tracing();

    // A --(public)--> T1 --(public)--> X --(public)--> T2 --(private)--> T3 --(public)--> Y --(public)--> T4 --(private)--> C
    // The forward hops between trampolines can be routed over public multi-hop paths (T1->T2 and T3->T4).
    // The last hop to the recipient is private, so A cannot build a direct route from the gossip graph.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((3, 4), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
            ((4, 5), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((5, 6), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((6, 7), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        8,
    )
    .await;

    let [node_a, node_t1, node_x, node_t2, node_t3, node_y, node_t4, node_c] =
        nodes.try_into().expect("8 nodes");

    // Capture initial balances for all nodes
    let all_nodes = [
        &node_a, &node_t1, &node_x, &node_t2, &node_t3, &node_y, &node_t4, &node_c,
    ];
    let balances_before = capture_balances(&all_nodes, &channels);

    // Wait until A learns T1 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;

    // Wait until A has the public channel update to reach the first trampoline.
    // (Channel announcements alone are not sufficient for path finding.)
    wait_until_graph_channel_has_update(&node_a, &node_a, &node_t1).await;

    // Wait until T1 has the public graph needed to route to T2 via X.
    wait_until_node_has_public_channels_at_least(&node_t1, 3).await;

    // Wait until T3 has the public graph needed to route to T4 via Y.
    wait_until_node_has_public_channels_at_least(&node_t3, 2).await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(1000),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![node_t2.get_public_key(), node_t4.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    let response = res.unwrap();
    let payment_hash = response.payment_hash;

    node_a.wait_until_payment_finished(payment_hash).await;

    // Capture balances after payment and calculate changes
    let balances_after = capture_balances(&all_nodes, &channels);
    let balance_changes = calculate_balance_changes(&balances_before, &balances_after);

    // Verify balance changes
    debug!("Balance changes for all nodes:");
    for (idx, (node, changes)) in all_nodes.iter().zip(balance_changes.iter()).enumerate() {
        debug!(
            "  Node {}: pubkey={:?}, changes={:?}",
            idx,
            node.get_public_key(),
            changes
        );
    }

    // Node A (sender) should have paid amount + fee
    let node_a_total_paid: i128 = balance_changes[0]
        .iter()
        .filter(|&&c| c < 0)
        .sum::<i128>()
        .abs();
    debug!("Node A total paid: {}", node_a_total_paid);
    assert_eq!(
        node_a_total_paid as u128,
        amount + response.fee,
        "Node A should pay amount + fee"
    );

    // Node C (receiver) should have received exactly the amount
    let node_c_total_received: i128 = balance_changes[7].iter().filter(|&&c| c > 0).sum();
    debug!("Node C total received: {}", node_c_total_received);
    assert_eq!(
        node_c_total_received as u128, amount,
        "Node C should receive exactly the amount"
    );

    // All intermediate nodes should have earned fees (net positive or zero)
    for (idx, changes) in balance_changes.iter().enumerate().skip(1).take(6) {
        let net_change: i128 = changes.iter().sum();
        debug!("Node {} net change: {}", idx, net_change);
        assert!(
            net_change >= 0,
            "Intermediate node {} should not lose money",
            idx
        );
    }

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    // first try without specifying right trampoline hops
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(1000),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![node_t4.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_err());

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(1000),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![node_t2.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    node_a.wait_until_failed(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_forwarding_prefers_better_channel_private_vs_public() {
    init_tracing();

    // A --(public)--> T1 --(public, expensive)--> C
    //               \-> (private, cheap) ------> C
    // Force trampoline routing via [T1]. When T1 forwards to C it should prefer the cheaper
    // channel regardless of whether it is private/public.
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    a_tlc_fee_proportional_millionths: Some(0),
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    // Public channel is intentionally expensive.
                    a_tlc_fee_proportional_millionths: Some(1_000_000_000),
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: false,
                    node_a_funding_amount: MIN_RESERVED_CKB + 100000,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    // Private channel is cheap.
                    a_tlc_fee_proportional_millionths: Some(0),
                    ..Default::default()
                },
            ),
        ],
        3,
        None,
    )
    .await;

    let [node_a, node_t1, node_c] = nodes.try_into().expect("3 nodes");

    let channel_a_t1 = channels[0];
    let channel_t1_c_public = channels[1];
    let channel_t1_c_private = channels[2];

    // Wait until A learns T1 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;

    // Ensure A has a usable public channel update to reach the first trampoline.
    wait_until_graph_channel_has_update(&node_a, &node_a, &node_t1).await;

    // Create an invoice on C that explicitly allows trampoline routing.
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    // Snapshot balances on both candidate T1->C channels so we can assert which one was used.
    let public_local_before = node_t1.get_local_balance_from_channel(channel_t1_c_public);
    let private_local_before = node_t1.get_local_balance_from_channel(channel_t1_c_private);

    // Keep the fee budget small enough that the expensive public channel is not feasible;
    // forwarding must choose the cheaper private channel.
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![node_t1.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    node_a
        .wait_until_payment_finished(res.unwrap().payment_hash)
        .await;
    tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;

    // Assert: the public channel was NOT used, and the private channel WAS used.
    // (If the public channel had been selected, it would show a balance change on T1.)
    let public_local_after = node_t1.get_local_balance_from_channel(channel_t1_c_public);
    let private_local_after = node_t1.get_local_balance_from_channel(channel_t1_c_private);
    assert_eq!(
        public_local_after, public_local_before,
        "public channel should not be used (channel_a_t1={channel_a_t1:?}, channel_t1_c_public={channel_t1_c_public:?}, channel_t1_c_private={channel_t1_c_private:?})"
    );
    assert!(
        private_local_after < private_local_before,
        "private channel should be used (channel_t1_c_private={channel_t1_c_private:?})"
    );
    assert!(
        private_local_before.saturating_sub(private_local_after) >= amount,
        "private channel local balance should decrease by at least the payment amount"
    );
}

#[tokio::test]
async fn test_trampoline_private_channel_basic() {
    init_tracing();

    // A --(private)--> B --(public)--> C --(public)--> D
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        4,
    )
    .await;

    let [node_a, _node_b, _node_c, node_d] = nodes.try_into().expect("3 nodes");

    let res = node_a
        .send_payment_keysend(&node_d, 1_000, false)
        .await
        .unwrap();

    eprintln!("payment sent with hash: {:?}", res.payment_hash);
    node_a.wait_until_success(res.payment_hash).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(1)).await;
}

#[tokio::test]
async fn test_trampoline_routing_connect_two_networks() {
    init_tracing();

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;

    let [_node_a, mut node_b] = nodes.try_into().expect("3 nodes");

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;

    let [mut node_d, _node_e, node_f] = nodes.try_into().expect("3 nodes");
    let node_b_nodes = node_b.get_network_nodes().await;

    assert!(!node_b_nodes.iter().any(|n| n.node_id == node_d.pubkey));

    // now create a private channel for node_b and node_d
    node_b.connect_to(&mut node_d).await;

    // ChannelAnnouncement verification requires node_b's chain actor to know the funding txs
    // for the remote cluster's channels. In this test each cluster has its own mock chain,
    // so we explicitly sync those funding txs to node_b.
    let remote_funding_txs = node_d.channels_tx_map.values().copied().collect::<Vec<_>>();
    for tx_hash in remote_funding_txs {
        if let Some(tx) = node_d.get_transaction_view_from_hash(tx_hash).await {
            let _ = node_b.submit_tx(tx).await;
        }
    }

    // Wait for gossip to merge the two graphs.
    for _ in 0..40 {
        let node_b_channels = node_b.get_network_channels().await;
        let node_b_nodes = node_b.get_network_nodes().await;
        if node_b_nodes.len() >= 5 && node_b_channels.len() >= 3 {
            break;
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(500)).await;
    }

    let _res = create_channel_with_nodes(
        &mut node_b,
        &mut node_d,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    tokio::time::sleep(tokio::time::Duration::from_secs(5)).await;

    let node_b_channels = node_b.get_network_channels().await;
    let node_b_nodes = node_b.get_network_nodes().await;

    // node_b nodes contains node_d
    assert!(node_b_nodes.iter().any(|n| n.node_id == node_d.pubkey));

    assert_eq!(node_b_nodes.len(), 5);
    assert_eq!(node_b_channels.len(), 4);

    let payment = node_b
        .send_payment_keysend(&node_f, 1_000, false)
        .await
        .unwrap();
    node_b.wait_until_success(payment.payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_rejects_tlc_expiry_limit_below_segment_budget() {
    init_tracing();

    // A --(public)--> T1 --(private)--> X --(private)--> C
    // A can only route to T1; T1 must forward over 2 private hops.
    // Set a tight `tlc_expiry_limit` that cannot cover the trampoline segment budget.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        4,
    )
    .await;

    let [node_a, node_t1, _node_x, node_c] = nodes.try_into().expect("4 nodes");

    // Ensure payer can route to the first trampoline.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_graph_channel_has_update(&node_a, &node_a, &node_t1).await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let segment_budget =
        TRAMPOLINE_FORWARDING_ROUTE_DELTA_COUNT * DEFAULT_TLC_EXPIRY_DELTA + MIN_TLC_EXPIRY_DELTA;
    let tight_limit = DEFAULT_FINAL_TLC_EXPIRY_DELTA + segment_budget - 1;

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(100_000),
            tlc_expiry_limit: Some(tight_limit),
            trampoline_hops: Some(vec![node_t1.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect_err("tlc_expiry_limit below trampoline segment budget should fail locally");
    assert!(res
        .to_string()
        .contains("trampoline tlc_expiry_delta exceeds tlc_expiry_limit"));
}

#[tokio::test]
async fn test_trampoline_error_wrapping_propagates_to_payer() {
    init_tracing();

    // A --(public)--> T1 --(public)--> T2 --(private)--> C
    // Build a trampoline-routed payment but make the final recipient fail (missing invoice),
    // then assert the payer sees the trampoline failure wrapper.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        4,
    )
    .await;

    let [node_a, node_t1, node_t2, node_c] = nodes.try_into().expect("4 nodes");

    // Wait until A learns T1 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;

    // Wait until A learns enough public channels to reach the first trampoline.
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;

    // Build an invoice for C but do NOT insert it on C, so the payment fails at the final
    // recipient (beyond the trampoline boundary) and must be wrapped for the payer.
    let amount: u128 = 1000;
    let preimage = gen_rand_sha256_hash();
    let invoice = node_c.build_basic_invoice(amount, preimage);
    // don't insert invoice on node_c
    // node_c.insert_invoice(invoice.clone(), Some(preimage));

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    let payment_hash = res.unwrap().payment_hash;
    node_a.wait_until_failed(payment_hash).await;

    let payment_res = node_a.get_payment_result(payment_hash).await;
    assert!(payment_res.failed_error.is_some());
}

#[tokio::test]
async fn test_trampoline_forwarding_fee_insufficient_due_to_rate_cap() {
    init_tracing();

    // A --(public, cheap)--> T1 --(public, expensive)--> C
    // Payer's max_fee_amount is clamped by max_fee_rate, causing T1's forwarding fee check to fail.
    let usable_cap = 20_000_000;
    let common_funding = MIN_RESERVED_CKB + usable_cap;

    let channels_params = vec![
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(10000),
                ..Default::default()
            },
        ),
    ];

    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 3, None).await;
    let [node_a, node_t1, node_c] = nodes.try_into().expect("3 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;

    let amount: u128 = 2000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_t1.get_public_key()]),
            max_fee_amount: Some(10_000_000),
            max_fee_rate: Some(5),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());

    let payment_hash = res.unwrap().payment_hash;
    node_a.wait_until_failed(payment_hash).await;
    let payment_res = node_a.get_payment_result(payment_hash).await;
    let failed_error = payment_res.failed_error.unwrap_or_default();
    debug!("Payment failed error: {failed_error}");
    assert!(failed_error.contains("FeeInsufficient"));
}

#[tokio::test]
async fn test_trampoline_hops_reject_duplicates_or_target() {
    init_tracing();

    // A --(public)--> T1 --(public)--> T2 --(private)--> C
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        4,
    )
    .await;

    let [node_a, node_t1, node_t2, node_c] = nodes.try_into().expect("4 nodes");

    // Duplicate hop (loop) should be rejected.
    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![
                node_t1.get_public_key(),
                node_t2.get_public_key(),
                node_t1.get_public_key(),
            ]),
            ..Default::default()
        })
        .await;
    assert!(res.is_err());
    let err_msg = res.err().unwrap().to_string();
    assert!(err_msg.contains("trampoline_hops must not contain duplicates"));

    // Target pubkey should not appear in trampoline hops.
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_c.get_public_key()]),
            ..Default::default()
        })
        .await;
    assert!(res.is_err());
    let err_msg = res.err().unwrap().to_string();
    assert!(err_msg.contains("trampoline_hops must not contain target_pubkey"));
}

#[tokio::test]
async fn test_trampoline_hop_feature_disabled_during_payment() {
    init_tracing();

    // A --(public)--> T1 --(public)--> T2 --(private)--> C
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        4,
    )
    .await;

    let [node_a, node_t1, node_t2, node_c] = nodes.try_into().expect("4 nodes");

    // Ensure A knows both hops support trampoline routing at creation time.
    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_node_supports_trampoline_routing(&node_a, &node_t2).await;
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;

    let amount: u128 = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(10_000),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    // Let the payment start, then disable trampoline feature on an intermediate hop.
    // node_a.wait_until_inflight(payment_hash).await;
    let mut features = FeatureVector::default();
    features.unset_trampoline_routing_required();
    node_t2.update_node_features_and_wait(features).await;

    // Ensure forwarding happens after the feature update is applied.
    node_t1.retry_send_payment(payment_hash, None).await;

    node_a.wait_until_failed(payment_hash).await;

    let node_t2_payment = node_t2.get_payment_session(payment_hash);
    assert!(node_t2_payment.is_none());

    let node_t1_payment = node_t1.get_payment_result(payment_hash).await;
    let failed_error_t1 = node_t1_payment.failed_error.unwrap_or_default();
    assert_eq!(failed_error_t1, "RequiredNodeFeatureMissing");

    let payment_res = node_a.get_payment_result(payment_hash).await;
    let failed_error = payment_res.failed_error.unwrap_or_default();
    assert_eq!(failed_error, "RequiredNodeFeatureMissing");
}

#[tokio::test]
async fn test_trampoline_multi_hops_fee_insufficient_then_success() {
    init_tracing();

    // A --(public, cheap)--> T1 --(public, expensive)--> T2 --(private, expensive)--> C
    // Multiple trampoline hops; low fee rates should fail with FeeInsufficient, higher rate succeeds.
    let usable_cap = 20_000_000;
    let common_funding = MIN_RESERVED_CKB + usable_cap;

    let channels_params = vec![
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(10000),
                ..Default::default()
            },
        ),
        (
            (2, 3),
            ChannelParameters {
                public: false,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(10000),
                ..Default::default()
            },
        ),
    ];

    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 4, None).await;
    let [node_a, node_t1, node_t2, node_c] = nodes.try_into().expect("4 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_node_has_public_channels_at_least(&node_a, 2).await;
    wait_until_node_has_public_channels_at_least(&node_t1, 2).await;

    let amount: u128 = 2000;
    let attempts = [1, 5];

    for max_fee_rate in attempts {
        let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
        let res = node_a
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
                max_fee_amount: Some(10_000_000),
                max_fee_rate: Some(max_fee_rate),
                ..Default::default()
            })
            .await;

        match res {
            Ok(payment) => {
                let payment_hash = payment.payment_hash;
                node_a.wait_until_failed(payment_hash).await;
                let payment_res = node_a.get_payment_result(payment_hash).await;
                let failed_error = payment_res.failed_error.unwrap_or_default();
                debug!("Payment failed error (rate={max_fee_rate}): {failed_error}");
                assert!(failed_error.contains("FeeInsufficient"));
            }
            Err(err) => {
                let err_msg = err.to_string();
                debug!("Payment send error (rate={max_fee_rate}): {err_msg}");
                assert!(err_msg.to_lowercase().contains("fee"));
            }
        }
    }

    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            max_fee_amount: Some(10_000_000),
            max_fee_rate: Some(1000),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok(), "send_payment should succeed with high fee");
    let payment_hash = res.unwrap().payment_hash;
    node_a.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_forwarding_rejects_missing_previous_tlc() {
    init_tracing();

    // A -- B. We send the internal forwarding command to B without previous_tlc.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;
    let node_b = &nodes[1];
    let payment_hash = gen_rand_sha256_hash();

    let (_sk, pk) = gen_rand_secp256k1_keypair_tuple();
    let final_target: Pubkey = pk.into();
    let payloads = vec![
        TrampolineHopPayload::Forward {
            next_node_id: final_target,
            amount_to_forward: 1000,
            build_max_fee_amount: 1000,
            tlc_expiry_delta: 144,
            tlc_expiry_limit: 5000,
            max_parts: None,
            hash_algorithm: HashAlgorithm::Sha256,
        },
        TrampolineHopPayload::Final {
            final_amount: 1000,
            final_tlc_expiry_delta: 144,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let path = vec![node_b.pubkey, final_target];
    let trampoline_onion_bytes = TrampolineOnionPacket::create(
        Privkey::from_slice(&[3u8; 32]),
        path,
        payloads,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create onion")
    .into_bytes();

    let mut current_hop = CurrentPaymentHopData {
        amount: 2000,
        expiry: 5000,
        payment_preimage: None,
        hash_algorithm: HashAlgorithm::Sha256,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop.set_trampoline_onion(trampoline_onion_bytes);

    let command = SendOnionPacketCommand {
        upstream_tlc_key: None,
        peeled_onion_packet: PeeledPaymentOnionPacket {
            current: current_hop,
            next: None,
            shared_secret: [0u8; 32],
        },
        previous_tlc: None,
        payment_hash,
        attempt_id: Some(1),
    };

    let (tx, rx) = tokio::sync::oneshot::channel();
    let msg = NetworkActorMessage::new_command(FiberActorCommand::SendPaymentOnionPacket(
        command,
        RpcReplyPort::from(tx),
    ));
    node_b
        .network_actor
        .send_message(msg)
        .expect("send message");

    let err = rx
        .await
        .expect("network actor should reject without closing the reply channel")
        .expect_err("missing previous_tlc should be rejected");
    assert_eq!(err.error_code(), TlcErrorCode::InvalidOnionPayload);
}

#[tokio::test]
async fn test_trampoline_final_keysend_rejects_inner_amount_above_actual_tlc() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;
    let [node_a, mut node_b] = nodes.try_into().expect("2 nodes");

    let actual_amount = 1000;
    let payment_hash = send_manual_trampoline_final_keysend_tlc(
        &node_a,
        &node_b,
        channels[0],
        actual_amount,
        actual_amount + 1,
        now_timestamp_as_millis_u64() + DEFAULT_FINAL_TLC_EXPIRY_DELTA,
        DEFAULT_FINAL_TLC_EXPIRY_DELTA,
    )
    .await;

    expect_add_tlc_failed(
        &mut node_b,
        payment_hash,
        TlcErrorCode::FinalIncorrectTlcAmount,
    )
    .await;
}

#[tokio::test]
async fn test_trampoline_final_keysend_rejects_expiry_shorter_than_inner_delta() {
    init_tracing();

    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;
    let [node_a, mut node_b] = nodes.try_into().expect("2 nodes");

    let amount = 1000;
    let payment_hash = send_manual_trampoline_final_keysend_tlc(
        &node_a,
        &node_b,
        channels[0],
        amount,
        amount,
        now_timestamp_as_millis_u64() + MIN_TLC_EXPIRY_DELTA + 5_000,
        DEFAULT_FINAL_TLC_EXPIRY_DELTA,
    )
    .await;

    expect_add_tlc_failed(
        &mut node_b,
        payment_hash,
        TlcErrorCode::FinalIncorrectExpiryDelta,
    )
    .await;
}

#[tokio::test]
async fn test_trampoline_forwarding_fee_insufficient_manual_packet() {
    init_tracing();
    // A -- B. We test B.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;

    // Deconstruct nodes
    let _node_a = &nodes[0];
    let node_b = &nodes[1];
    let channel_ab = channels[0];

    let payment_hash = gen_rand_sha256_hash();

    // 1. Construct Trampoline Onion for B
    // B should forward 1000 to some final target.
    let (_sk, pk) = gen_rand_secp256k1_keypair_tuple();
    let final_target: Pubkey = pk.into();

    let forward_payload = TrampolineHopPayload::Forward {
        next_node_id: final_target,
        amount_to_forward: 1000,
        build_max_fee_amount: 0,
        tlc_expiry_delta: 144,
        tlc_expiry_limit: 5000,
        max_parts: None,
        hash_algorithm: HashAlgorithm::Sha256,
    };

    // Path: [B, Final].
    let payloads = vec![
        forward_payload,
        TrampolineHopPayload::Final {
            final_amount: 1000,
            final_tlc_expiry_delta: 144,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let path = vec![node_b.pubkey, final_target];

    let session_key = Privkey::from_slice(&[2u8; 32]);
    let trampoline_onion_bytes = TrampolineOnionPacket::create(
        session_key,
        path,
        payloads,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create onion")
    .into_bytes();

    // 2. Mock incoming packet stats
    // Incoming amount 900 < 1000
    let mut current_hop_data = CurrentPaymentHopData {
        amount: 900,
        expiry: 5000,
        payment_preimage: None,
        hash_algorithm: HashAlgorithm::Sha256,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop_data.set_trampoline_onion(trampoline_onion_bytes);
    let peeled_packet = PeeledPaymentOnionPacket {
        current: current_hop_data,
        shared_secret: [0u8; 32],
        next: None,
    };

    let (sender, receiver) = oneshot::channel();
    let command = FiberActorCommand::SendPaymentOnionPacket(
        SendOnionPacketCommand {
            upstream_tlc_key: None,
            peeled_onion_packet: peeled_packet,
            previous_tlc: Some(PrevTlcInfo {
                prev_channel_id: channel_ab,
                prev_tlc_id: 1,
                forwarding_fee: 0,
                shared_secret: None,
            }),
            payment_hash,
            attempt_id: None,
        },
        RpcReplyPort::from(sender),
    );

    node_b
        .network_actor
        .send_message(NetworkActorMessage::new_command(command))
        .expect("send command");

    // 3. Assert Error
    let res = receiver.await.expect("recv result");
    match res {
        Err(tlc_err) => {
            assert_eq!(tlc_err.error_code, TlcErrorCode::FeeInsufficient);
        }
        Ok(_) => panic!("Should have failed with FeeInsufficient"),
    }
}

#[tokio::test]
async fn test_trampoline_forwarding_fee_insufficient_equal_amount() {
    init_tracing();
    // A -- B. We test B.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;

    // Deconstruct nodes
    let node_b = &nodes[1];
    let channel_ab = channels[0];

    let payment_hash = gen_rand_sha256_hash();

    // Construct Trampoline Onion for B
    let (_sk, pk) = gen_rand_secp256k1_keypair_tuple();
    let final_target: Pubkey = pk.into();

    let forward_payload = TrampolineHopPayload::Forward {
        next_node_id: final_target,
        amount_to_forward: 1000,
        build_max_fee_amount: 0,
        tlc_expiry_delta: 144,
        tlc_expiry_limit: 5000,
        max_parts: None,
        hash_algorithm: HashAlgorithm::Sha256,
    };

    // Path: [B, Final].
    let payloads = vec![
        forward_payload,
        TrampolineHopPayload::Final {
            final_amount: 1000,
            final_tlc_expiry_delta: 144,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let path = vec![node_b.pubkey, final_target];

    let session_key = Privkey::from_slice(&[2u8; 32]);
    let trampoline_onion_bytes = TrampolineOnionPacket::create(
        session_key,
        path,
        payloads,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create onion")
    .into_bytes();

    // Incoming amount equals amount_to_forward -> should be treated as insufficient fee
    let mut current_hop_data = CurrentPaymentHopData {
        amount: 1000,
        expiry: 5000,
        payment_preimage: None,
        hash_algorithm: HashAlgorithm::Sha256,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop_data.set_trampoline_onion(trampoline_onion_bytes);
    let peeled_packet = PeeledPaymentOnionPacket {
        current: current_hop_data,
        shared_secret: [0u8; 32],
        next: None,
    };

    let (sender, receiver) = oneshot::channel();
    let command = FiberActorCommand::SendPaymentOnionPacket(
        SendOnionPacketCommand {
            upstream_tlc_key: None,
            peeled_onion_packet: peeled_packet,
            previous_tlc: Some(PrevTlcInfo {
                prev_channel_id: channel_ab,
                prev_tlc_id: 1,
                forwarding_fee: 0,
                shared_secret: None,
            }),
            payment_hash,
            attempt_id: None,
        },
        RpcReplyPort::from(sender),
    );

    node_b
        .network_actor
        .send_message(NetworkActorMessage::new_command(command))
        .expect("send command");

    let res = receiver.await.expect("recv result");
    match res {
        Err(tlc_err) => {
            assert_eq!(tlc_err.error_code, TlcErrorCode::FeeInsufficient);
        }
        Ok(_) => panic!("Should have failed with FeeInsufficient"),
    }
}

#[tokio::test]
async fn test_trampoline_forwarding_rejects_outgoing_expiry_beyond_upstream_budget() {
    init_tracing();

    // A -- B -- C. We test B's trampoline forwarding boundary.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;
    let [_node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    let channel_ab = channels[0];

    node_b
        .with_network_graph_mut(|graph| graph.set_fixed_rand_expiry_delta(0))
        .await;
    wait_until_graph_channel_has_update(&node_b, &node_b, &node_c).await;

    let payment_hash = gen_rand_sha256_hash();
    let amount_to_forward = 1000;
    let forwarding_fee = 100;
    let incoming_amount = amount_to_forward + forwarding_fee;
    let upstream_expiry =
        now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA + MIN_TLC_EXPIRY_DELTA;

    let mut node_b_state = node_b.get_channel_actor_state(channel_ab);
    node_b_state.tlc_state.add_received_tlc(TlcInfo {
        upstream_tlc_key: None,
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(1),
        amount: incoming_amount,
        payment_hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: upstream_expiry,
        hash_algorithm: HashAlgorithm::Sha256,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::new(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
    });
    node_b.update_channel_actor_state(node_b_state, None).await;

    let forward_payload = TrampolineHopPayload::Forward {
        next_node_id: node_c.pubkey,
        amount_to_forward,
        build_max_fee_amount: forwarding_fee,
        tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
        tlc_expiry_limit: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
        max_parts: None,
        hash_algorithm: HashAlgorithm::Sha256,
    };
    let payloads = vec![
        forward_payload,
        TrampolineHopPayload::Final {
            final_amount: amount_to_forward,
            final_tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            payment_preimage: None,
            custom_records: None,
        },
    ];
    let trampoline_onion_bytes = TrampolineOnionPacket::create(
        Privkey::from_slice(&[2u8; 32]),
        vec![node_b.pubkey, node_c.pubkey],
        payloads,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create onion")
    .into_bytes();

    let mut current_hop_data = CurrentPaymentHopData {
        amount: incoming_amount,
        expiry: upstream_expiry,
        payment_preimage: None,
        hash_algorithm: HashAlgorithm::Sha256,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop_data.set_trampoline_onion(trampoline_onion_bytes);

    let peeled_packet = PeeledPaymentOnionPacket {
        current: current_hop_data,
        shared_secret: [0u8; 32],
        next: None,
    };

    let (sender, receiver) = oneshot::channel();
    let command = FiberActorCommand::SendPaymentOnionPacket(
        SendOnionPacketCommand {
            upstream_tlc_key: None,
            peeled_onion_packet: peeled_packet,
            previous_tlc: Some(PrevTlcInfo::new_with_shared_secret(
                channel_ab,
                1,
                forwarding_fee,
                [0u8; 32],
            )),
            payment_hash,
            attempt_id: None,
        },
        RpcReplyPort::from(sender),
    );

    node_b
        .network_actor
        .send_message(NetworkActorMessage::new_command(command))
        .expect("send command");

    let res = receiver.await.expect("recv result");
    match res {
        Err(tlc_err) => assert_eq!(tlc_err.error_code, TlcErrorCode::IncorrectTlcExpiry),
        Ok(_) => panic!("Should have failed with IncorrectTlcExpiry"),
    }
}

/// Drives B's trampoline forwarding boundary with an inbound A-B TLC bound to
/// `upstream_hash_algorithm` and an inner trampoline `Forward` payload that selects
/// `inner_hash_algorithm` for the outgoing B-C payment. Returns the network actor reply.
async fn send_manual_trampoline_forward(
    node_b: &NetworkNode,
    node_c: &NetworkNode,
    channel_ab: Hash256,
    upstream_hash_algorithm: HashAlgorithm,
    inner_hash_algorithm: HashAlgorithm,
    upstream_expiry: u64,
    upstream_removed: bool,
) -> Result<(), TlcErr> {
    let payment_hash = gen_rand_sha256_hash();
    let amount_to_forward = 1000u128;
    let forwarding_fee = 100u128;
    let incoming_amount = amount_to_forward + forwarding_fee;

    let mut node_b_state = node_b.get_channel_actor_state(channel_ab);
    node_b_state.tlc_state.add_received_tlc(TlcInfo {
        upstream_tlc_key: None,
        status: TlcStatus::Inbound(InboundTlcStatus::Committed),
        tlc_id: TLCId::Received(1),
        amount: incoming_amount,
        payment_hash,
        total_amount: None,
        payment_secret: None,
        attempt_id: None,
        expiry: upstream_expiry,
        hash_algorithm: upstream_hash_algorithm,
        onion_packet: None,
        shared_secret: [0u8; 32],
        is_trampoline_hop: false,
        created_at: CommitmentNumbers::new(),
        removed_reason: None,
        forwarding_tlc: None,
        removed_confirmed_at: None,
        applied_flags: AppliedFlags::empty(),
    });
    if upstream_removed {
        node_b_state
            .tlc_state
            .get_mut(&TLCId::Received(1))
            .unwrap()
            .removed_reason = Some(RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
            TlcErr::new(TlcErrorCode::TemporaryNodeFailure),
            &[0; 32],
        )));
    }
    node_b.update_channel_actor_state(node_b_state, None).await;

    let trampoline_onion_bytes = TrampolineOnionPacket::create(
        Privkey::from_slice(&[2u8; 32]),
        vec![node_b.pubkey, node_c.pubkey],
        vec![
            TrampolineHopPayload::Forward {
                next_node_id: node_c.pubkey,
                amount_to_forward,
                build_max_fee_amount: forwarding_fee,
                tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                tlc_expiry_limit: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                max_parts: None,
                hash_algorithm: inner_hash_algorithm,
            },
            TrampolineHopPayload::Final {
                final_amount: amount_to_forward,
                final_tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
                payment_preimage: None,
                custom_records: None,
            },
        ],
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create onion")
    .into_bytes();

    let mut current_hop_data = CurrentPaymentHopData {
        amount: incoming_amount,
        expiry: upstream_expiry,
        payment_preimage: None,
        hash_algorithm: upstream_hash_algorithm,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop_data.set_trampoline_onion(trampoline_onion_bytes);

    let (sender, receiver) = oneshot::channel();
    let command = FiberActorCommand::SendPaymentOnionPacket(
        SendOnionPacketCommand {
            upstream_tlc_key: None,
            peeled_onion_packet: PeeledPaymentOnionPacket {
                current: current_hop_data,
                shared_secret: [0u8; 32],
                next: None,
            },
            previous_tlc: Some(PrevTlcInfo::new_with_shared_secret(
                channel_ab,
                1,
                forwarding_fee,
                [0u8; 32],
            )),
            payment_hash,
            attempt_id: None,
        },
        RpcReplyPort::from(sender),
    );

    node_b
        .network_actor
        .send_message(NetworkActorMessage::new_command(command))
        .expect("send command");

    receiver.await.expect("recv result")
}

#[derive(Debug)]
struct ReentrantHostedDeliveryPort {
    network: ActorRef<NetworkActorMessage>,
    callback_completed: Arc<Notify>,
}

#[async_trait::async_trait]
impl HostedDeliveryPort for ReentrantHostedDeliveryPort {
    async fn accept_trampoline_delivery(
        &self,
        _request: TrampolineForwardingRequest,
    ) -> Result<DeliveryDecision, String> {
        // Cold tenant activation calls back into this actor to register its peer.
        // A normal mailbox round-trip reproduces the same wait-for relationship.
        ractor::call_t!(
            self.network,
            |reply| NetworkActorMessage::new_command(FiberActorCommand::GetInflightPaymentCount(
                reply
            )),
            1_000
        )
        .map_err(|error| format!("public actor could not handle activation callback: {error}"))??;
        self.callback_completed.notify_one();
        Ok(DeliveryDecision::Buffered)
    }

    async fn decide_payment_outcome(
        &self,
        _request: PaymentOutcomeRequest,
    ) -> Result<PaymentOutcomeDecision, String> {
        Err("not used by this test".to_string())
    }

    fn report_settled_payment(&self, _outcome: SettledPaymentOutcome) {}

    fn report_tenant_channel(&self, _tenant_pubkey: Pubkey, _channel_id: Hash256, _online: bool) {}
}

#[tokio::test]
async fn test_hosted_delivery_acceptance_does_not_block_public_network_actor() {
    init_tracing();
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;
    let [_payer, trampoline, recipient] = nodes.try_into().expect("3 nodes");
    let callback_completed = Arc::new(Notify::new());
    trampoline
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            PublicNetworkCommand::SetDeliveryPort(Arc::new(ReentrantHostedDeliveryPort {
                network: trampoline.network_actor.clone(),
                callback_completed: callback_completed.clone(),
            })),
        ))
        .expect("attach hosted delivery port");

    let result = tokio::time::timeout(
        Duration::from_secs(3),
        send_manual_trampoline_forward(
            &trampoline,
            &recipient,
            channels[0],
            HashAlgorithm::CkbHash,
            HashAlgorithm::CkbHash,
            now_timestamp_as_millis_u64()
                + DEFAULT_FINAL_TLC_EXPIRY_DELTA
                + 2 * DEFAULT_TLC_EXPIRY_DELTA,
            false,
        ),
    )
    .await
    .expect("trampoline admission should not stall");
    assert!(
        result.is_ok(),
        "activation callback must complete: {result:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), callback_completed.notified())
        .await
        .expect("hosted delivery accepted after the public actor callback");
}

#[tokio::test]
async fn test_trampoline_forwarding_rejects_hash_algorithm_mismatch() {
    init_tracing();

    // A -- B -- C. The inbound A-B TLC is bound to CkbHash, while the inner trampoline
    // `Forward` payload asks B to pay C under Sha256 for the same payment hash. B must
    // reject the mismatch before starting the downstream payment, otherwise C could
    // fulfill a preimage that the upstream A-B TLC cannot claim. The upstream expiry is
    // valid for forwarding, so the hash-algorithm guard is the only reason to reject.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;
    let [_node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    let channel_ab = channels[0];

    let res = send_manual_trampoline_forward(
        &node_b,
        &node_c,
        channel_ab,
        HashAlgorithm::CkbHash,
        HashAlgorithm::Sha256,
        now_timestamp_as_millis_u64()
            + DEFAULT_FINAL_TLC_EXPIRY_DELTA
            + 2 * DEFAULT_TLC_EXPIRY_DELTA,
        false,
    )
    .await;

    let tlc_err = res.expect_err("hash algorithm mismatch must be rejected");
    assert_eq!(tlc_err.error_code, TlcErrorCode::InvalidOnionPayload);

    // ===============================================================================
    // A -- B -- C. Both the inbound A-B TLC and the inner trampoline payload use
    // CkbHash, so the trampoline hash-algorithm boundary must accept the forward and
    // start the downstream B-C payment.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;
    let [_node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    let channel_ab = channels[0];

    let res = send_manual_trampoline_forward(
        &node_b,
        &node_c,
        channel_ab,
        HashAlgorithm::CkbHash,
        HashAlgorithm::CkbHash,
        now_timestamp_as_millis_u64()
            + DEFAULT_FINAL_TLC_EXPIRY_DELTA
            + 2 * DEFAULT_TLC_EXPIRY_DELTA,
        false,
    )
    .await;

    assert!(
        res.is_ok(),
        "matching hash algorithms must be accepted: {res:?}"
    );
}

#[tokio::test]
async fn test_ordinary_trampoline_rejects_removed_upstream_before_dispatch() {
    init_tracing();
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        3,
    )
    .await;
    let [_payer, trampoline, recipient] = nodes.try_into().expect("3 nodes");
    let result = send_manual_trampoline_forward(
        &trampoline,
        &recipient,
        channels[0],
        HashAlgorithm::CkbHash,
        HashAlgorithm::CkbHash,
        now_timestamp_as_millis_u64()
            + DEFAULT_FINAL_TLC_EXPIRY_DELTA
            + 2 * DEFAULT_TLC_EXPIRY_DELTA,
        true,
    )
    .await;
    assert!(
        result.is_err(),
        "removed upstream must not start a downstream payment"
    );
}

#[tokio::test]
async fn test_trampoline_final_rejects_expiry_below_inner_delta() {
    init_tracing();

    let (node_a, mut node_b, channel_id) =
        create_nodes_with_established_channel(HUGE_CKB_AMOUNT, HUGE_CKB_AMOUNT, true).await;

    let amount = 1000;
    let hash_algorithm = HashAlgorithm::Sha256;
    let payment_preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = hash_algorithm.hash(payment_preimage).into();
    let add_tlc_expiry = now_timestamp_as_millis_u64() + DEFAULT_TLC_EXPIRY_DELTA;

    let trampoline_onion_bytes = TrampolineOnionPacket::create(
        Privkey::from_slice(&[2u8; 32]),
        vec![node_b.pubkey],
        vec![TrampolineHopPayload::Final {
            final_amount: amount,
            final_tlc_expiry_delta: DEFAULT_FINAL_TLC_EXPIRY_DELTA,
            payment_preimage: Some(payment_preimage),
            custom_records: None,
        }],
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create trampoline onion")
    .into_bytes();

    let mut final_hop = PaymentHopData {
        amount,
        expiry: add_tlc_expiry,
        hash_algorithm,
        ..Default::default()
    };
    final_hop.set_trampoline_onion(trampoline_onion_bytes);
    let hops_infos = vec![
        PaymentHopData {
            amount,
            expiry: add_tlc_expiry,
            next_hop: Some(node_b.pubkey),
            hash_algorithm,
            ..Default::default()
        },
        final_hop,
    ];
    let packet = PeeledPaymentOnionPacket::create(
        Privkey::from_slice(&[3u8; 32]),
        hops_infos,
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("create payment onion");

    let message = |rpc_reply| -> NetworkActorMessage {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id,
                command: ChannelCommand::AddTlc(
                    AddTlcCommand {
                        upstream_tlc_key: None,
                        amount,
                        payment_hash,
                        attempt_id: None,
                        expiry: add_tlc_expiry,
                        hash_algorithm,
                        onion_packet: packet.next.clone(),
                        shared_secret: packet.shared_secret,
                        is_trampoline_hop: false,
                        previous_tlc: None,
                    },
                    rpc_reply,
                ),
            },
        ))
    };

    let res = call!(node_a.network_actor, message).expect("node_a alive");
    assert!(res.is_ok());

    let node_b_pubkey = node_b.pubkey;
    node_b
        .expect_event(|event| match event {
            NetworkServiceEvent::DebugEvent(DebugEvent::AddTlcFailed(
                pubkey,
                failed_payment_hash,
                err,
            )) => {
                assert_eq!(pubkey, &node_b_pubkey);
                assert_eq!(failed_payment_hash, &payment_hash);
                assert_eq!(err.error_code, TlcErrorCode::FinalIncorrectExpiryDelta);
                true
            }
            _ => false,
        })
        .await;
}

#[tokio::test]
async fn test_trampoline_routing_loop_failure_insufficient_fee() {
    init_tracing();

    // A -- B -- C -- D -- E
    // A uses B -> C -> D as trampoline hops to pay E.
    // Path: A -> B -> C -> D -> E.
    // Test expects failure because max_fee_amount is set to 0.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((2, 3), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((3, 4), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
        ],
        5,
    )
    .await;

    let [node_a, node_b, node_c, node_d, node_e] = nodes.try_into().expect("5 nodes");

    // Ensure A has full graph info to validate trampoline supports
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;
    wait_until_node_supports_trampoline_routing(&node_a, &node_c).await;
    wait_until_node_supports_trampoline_routing(&node_a, &node_d).await;
    wait_until_node_supports_trampoline_routing(&node_a, &node_e).await;

    let amount = 1000;
    let (invoice, _preimage) = node_e.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            // Set fee budget to 0, which should be insufficient for 3 trampoline hops
            max_fee_amount: Some(0),
            trampoline_hops: Some(vec![
                node_b.get_public_key(),
                node_c.get_public_key(),
                node_d.get_public_key(),
            ]),
            ..Default::default()
        })
        .await;

    // Should fail locally at A during route/fee calculation
    assert!(res.is_err());
    let err_msg = res.err().unwrap().to_string();
    assert!(err_msg.contains("max_fee_amount too low") || err_msg.contains("fee"));
    // Match graph.rs error
}

#[tokio::test]
async fn test_trampoline_routing_retry_with_intermediate_failure() {
    init_tracing();

    // Node indices:
    // A: 0
    // B: 1 (Trampoline)
    // C: 2 (Receiver)
    // P1: 3 (Path 1 - Cheap but Broken)
    // P2: 4 (Path 2 - Expensive but Working)

    let usable_cap = 20_000_000;
    let common_funding = MIN_RESERVED_CKB + usable_cap;

    let channels_params = vec![
        // A -> B
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                ..Default::default()
            },
        ),
        // B -> P1 (Low Fee)
        (
            (1, 3),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // P1 -> C (Low Fee)
        (
            (3, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // B -> P2 (High Fee)
        (
            (1, 4),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(10000),
                ..Default::default()
            },
        ),
        // P2 -> C (Low Fee)
        (
            (4, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
    ];

    let (nodes, _channels_map) =
        create_n_nodes_network_with_params(&channels_params, 5, None).await;
    let [node_a, node_b, node_c, node_p1, _node_p2] = nodes.try_into().expect("5 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;
    wait_until_node_has_public_channels_at_least(&node_b, 5).await;

    // Drain P1 -> C
    let drain_amount = usable_cap - 1000;

    let (invoice_drain, _preimage_drain) = node_c.gen_basic_invoice(drain_amount);

    let res = node_p1
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_drain.to_string()),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    node_p1.wait_until_success(res.unwrap().payment_hash).await;

    // Trampoline Payment A -> B -> C
    // Amount 2000 (Greater than 1000 left on P1->C)
    // B should try B->P1->C first (cost 0), fail, then retry B->P2->C.

    let amount_expr = 2000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount_expr);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            max_fee_amount: Some(1000000),
            max_fee_rate: Some(10),
            ..Default::default()
        })
        .await;
    assert!(res.is_ok());
    node_a.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_two_hops_both_retry_success() {
    init_tracing();
    // Topology: A -> T1 -> T2 -> C
    // T1 -> T2 has 2 paths: via P1 (drained/fail), via P2 (ok)
    // T2 -> C has 2 paths: via Q1 (drained/fail), via Q2 (ok)

    // Indices:
    // A: 0
    // T1: 1
    // T2: 2
    // C: 3
    // P1: 4
    // P2: 5
    // Q1: 6
    // Q2: 7

    let usable_cap = 20_000_000;
    let common_funding = MIN_RESERVED_CKB + usable_cap;

    let channels_params = vec![
        // A -> T1
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                ..Default::default()
            },
        ),
        // T1 -> P1 (Cheap, to be drained)
        (
            (1, 4),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // P1 -> T2
        (
            (4, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // T1 -> P2 (Expensive, working)
        (
            (1, 5),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(10000), // Expensive
                ..Default::default()
            },
        ),
        // P2 -> T2
        (
            (5, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // T2 -> Q1 (Cheap, to be drained)
        (
            (2, 6),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // Q1 -> C
        (
            (6, 3),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // T2 -> Q2 (Expensive, working)
        (
            (2, 7),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(10000), // Expensive
                ..Default::default()
            },
        ),
        // Q2 -> C
        (
            (7, 3),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
    ];

    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 8, None).await;
    let [node_a, node_t1, node_t2, node_c, node_p1, _node_p2, node_q1, _node_q2] =
        nodes.try_into().expect("8 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_node_supports_trampoline_routing(&node_a, &node_t2).await;

    // We need to wait for public channel updates. With 8 nodes, propagation might take a moment.
    wait_until_node_has_public_channels_at_least(&node_t1, 9).await; // 9 total channels in network
    wait_until_node_has_public_channels_at_least(&node_t2, 9).await;

    // Drain P1 (T1 -> P1 -> T2 path)
    let drain_amount = usable_cap - 1000;

    // Drain P1->T2
    {
        let (invoice, _preimage) = node_t2.gen_basic_invoice(drain_amount);
        let res = node_p1
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await;
        assert!(res.is_ok());
        node_p1.wait_until_success(res.unwrap().payment_hash).await;
    }

    // Drain Q1->C (T2 -> Q1 -> C path)
    {
        let (invoice, _preimage) = node_c.gen_basic_invoice(drain_amount);
        let res = node_q1
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await;
        assert!(res.is_ok());
        node_q1.wait_until_success(res.unwrap().payment_hash).await;
    }

    // Now send actual payment A -> T1 -> T2 -> C.
    // Amount 2000.
    // T1 will try T1->P1->T2. P1->T2 has 1000 < 2000. Fail.
    // T1 should retry T1->P2->T2. works.
    // T2 receives via P2.
    // T2 will try T2->Q1->C. Q1->C has 1000 < 2000. Fail.
    // T2 should retry T2->Q2->C. works.

    let amount = 2000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            max_fee_amount: Some(10_000_000), // Enough for expensive paths
            max_fee_rate: Some(1000),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    node_a.wait_until_success(res.unwrap().payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_mid_failure_propagates_back() {
    init_tracing();
    // Topology: A -> T1 -> T2 -> C
    // T1->T2: 1 path (Direct or indirect, doesn't matter, assume working)
    // T2->C: 2 paths (Q1, Q2), both drained.

    // Indices:
    // A: 0
    // T1: 1
    // T2: 2
    // C: 3
    // Q1: 4
    // Q2: 5

    let usable_cap = 20_000_000;
    let common_funding = MIN_RESERVED_CKB + usable_cap;

    let channels_params = vec![
        // A -> T1
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                ..Default::default()
            },
        ),
        // T1 -> T2 (Direct for simplicity here)
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                ..Default::default()
            },
        ),
        // T2 -> Q1
        (
            (2, 4),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // Q1 -> C
        (
            (4, 3),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                ..Default::default()
            },
        ),
        // T2 -> Q2
        (
            (2, 5),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                a_tlc_fee_proportional_millionths: Some(0),
                ..Default::default()
            },
        ),
        // Q2 -> C
        (
            (5, 3),
            ChannelParameters {
                public: true,
                node_a_funding_amount: common_funding,
                node_b_funding_amount: common_funding,
                ..Default::default()
            },
        ),
    ];

    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 6, None).await;
    let [node_a, node_t1, node_t2, node_c, node_q1, node_q2] = nodes.try_into().expect("6 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_node_supports_trampoline_routing(&node_a, &node_t2).await;
    wait_until_node_has_public_channels_at_least(&node_t2, 6).await;

    // Drain Q1->C
    {
        let drain_amount = usable_cap - 1000;
        let (invoice, _preimage) = node_c.gen_basic_invoice(drain_amount);
        let res = node_q1
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await;
        assert!(res.is_ok());
        node_q1.wait_until_success(res.unwrap().payment_hash).await;
    }

    // Drain Q2->C
    {
        let drain_amount = usable_cap - 1000;
        let (invoice, _preimage) = node_c.gen_basic_invoice(drain_amount);
        let res = node_q2
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                ..Default::default()
            })
            .await;
        assert!(res.is_ok());
        node_q2.wait_until_success(res.unwrap().payment_hash).await;
    }

    // Payment A -> T1 -> T2 -> C. Amount 2000.
    // T2 fails to find path to C (or finds it but fails at runtime).
    // T2 should report error back to T1, T1 back to A.

    let amount = 2000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_t1.get_public_key(), node_t2.get_public_key()]),
            max_fee_amount: Some(10_000_000),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());

    // Wait for failure
    let payment_hash = res.unwrap().payment_hash;
    node_a.wait_until_failed(payment_hash).await;
    let payment_res = node_a.get_payment_result(payment_hash).await;
    assert!(payment_res.failed_error.is_some());
}

#[tokio::test]
async fn test_trampoline_routing_concurrent_payments() {
    init_tracing();
    // Topology:
    // A -> T -> B
    // C -> T -> D
    // Four distinct payments passing through T concurrently.

    let channels_params = vec![
        // A -> T
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        // T -> B
        (
            (1, 2),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        // C -> T
        (
            (3, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        // T -> D
        (
            (1, 4),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
    ];

    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 5, None).await;
    let [node_a, node_t, node_b, node_c, node_d] = nodes.try_into().expect("5 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;
    wait_until_node_supports_trampoline_routing(&node_c, &node_t).await;
    wait_until_node_has_public_channels_at_least(&node_t, 4).await;
    wait_until_node_has_public_channels_at_least(&node_a, 4).await;
    wait_until_node_has_public_channels_at_least(&node_c, 4).await;

    // Prepare Payment 1: A -> T -> B
    let amount1 = 1000;
    let (invoice1, _preimage1) = node_b.gen_basic_invoice(amount1);

    // Prepare Payment 2: C -> T -> D
    let amount2 = 2000;
    let (invoice2, _preimage2) = node_d.gen_basic_invoice(amount2);

    // Execute concurrently
    let pay1_fut = node_a.send_payment(SendPaymentCommand {
        invoice: Some(invoice1.to_string()),
        trampoline_hops: Some(vec![node_t.get_public_key()]),
        max_fee_amount: Some(amount1),
        ..Default::default()
    });

    let pay2_fut = node_c.send_payment(SendPaymentCommand {
        invoice: Some(invoice2.to_string()),
        trampoline_hops: Some(vec![node_t.get_public_key()]),
        max_fee_amount: Some(amount2),
        ..Default::default()
    });

    let (res1, res2) = tokio::join!(pay1_fut, pay2_fut);

    assert!(res1.is_ok());
    assert!(res2.is_ok());

    let hash1 = res1.unwrap().payment_hash;
    let hash2 = res2.unwrap().payment_hash;

    // Wait for both
    let wait1 = node_a.wait_until_success(hash1);
    let wait2 = node_c.wait_until_success(hash2);

    tokio::join!(wait1, wait2);
}

#[tokio::test]
async fn test_trampoline_routing_no_path_found() {
    init_tracing();
    // A -> T.
    // B exists but is disconnected from T.
    // A -> T -> B.

    let channels_params = vec![
        // A -> T
        (
            (0, 1),
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
    ];

    // 3 nodes: A, T, B. B is isolated.
    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 3, None).await;
    let [node_a, node_t, node_b] = nodes.try_into().expect("3 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;

    let amount = 1000;
    let (invoice, _preimage) = node_b.gen_basic_invoice(amount);

    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(1000),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    node_a.wait_until_failed(payment_hash).await;
    let result = node_a.get_payment_result(payment_hash).await;
    let err = result.failed_error.unwrap();
    // Likely "RouteNotFound" or similar wrapping.
    debug!("Payment failed as expected with: {:?}", err);
}

#[tokio::test]
async fn test_trampoline_buffered_dispatch_missing_channel_leaves_upstream_pending() {
    init_tracing();
    let params = ChannelParameters {
        public: true,
        node_a_funding_amount: HUGE_CKB_AMOUNT,
        node_b_funding_amount: HUGE_CKB_AMOUNT,
        ..Default::default()
    };
    let (nodes, _) = create_n_nodes_network_with_params(&[((0, 1), params)], 3, None).await;
    let [payer, trampoline, recipient] = nodes.try_into().expect("3 nodes");
    wait_until_node_supports_trampoline_routing(&payer, &trampoline).await;
    set_test_trampoline_settlement_paused(&trampoline, true).await;
    let (invoice, _) = recipient.gen_basic_invoice(1_000);
    let payment_hash = payer
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(1_000),
            trampoline_hops: Some(vec![trampoline.get_public_key()]),
            ..Default::default()
        })
        .await
        .unwrap()
        .payment_hash;
    wait_until_async_timeout(|| async {
        trampoline
            .store
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Failed)
            && trampoline.get_inflight_payment_count().await == 0
    })
    .await;
    assert_eq!(
        payer.get_payment_result(payment_hash).await.status,
        PaymentStatus::Inflight,
        "errors after session creation must use the existing settlement lifecycle"
    );
    let mut existing = trampoline.store.get_payment_session(payment_hash).unwrap();
    let data = &existing.request;
    let context = data.trampoline_context.as_ref().unwrap();
    let request = TrampolineForwardingRequest {
        payment_hash,
        next_node_id: data.target_pubkey,
        amount_to_forward: data.amount,
        hash_algorithm: context.hash_algorithm,
        build_max_fee_amount: data.max_fee_amount.unwrap(),
        tlc_expiry_delta: data.final_tlc_expiry_delta,
        tlc_expiry_limit: data.tlc_expiry_limit,
        max_parts: data.max_parts,
        udt_type_script: data.udt_type_script.clone(),
        remaining_trampoline_onion: context.remaining_trampoline_onion.clone(),
        previous_tlc: context.previous_tlcs[0],
        max_outgoing_tlc_expiry: context.max_outgoing_tlc_expiry.unwrap(),
    };
    // Model a different execution of this hash. A missing hosted channel must
    // reject dispatch without touching this unrelated session or failing upstream.
    existing.status = PaymentStatus::Success;
    existing
        .request
        .trampoline_context
        .as_mut()
        .unwrap()
        .previous_tlcs[0]
        .prev_tlc_id += 1;
    trampoline.store.insert_payment_session(existing);
    let result = call!(trampoline.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::DispatchBufferedTrampoline {
            request,
            reply,
        })
    })
    .unwrap();
    assert!(matches!(
        result,
        Err(crate::fiber::delivery::DeliveryDispatchError::Temporary { .. })
    ));
    assert!(
        tokio::time::timeout(
            Duration::from_secs(1),
            payer.wait_until_failed(payment_hash)
        )
        .await
        .is_err(),
        "buffered rejection must leave upstream failure/retry to the LSP caller"
    );
    assert_eq!(
        payer.get_payment_result(payment_hash).await.status,
        PaymentStatus::Inflight
    );
    assert_eq!(
        trampoline
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Success
    );
}

#[tokio::test]
async fn test_trampoline_same_trampoline_second_payer_same_invoice() {
    init_tracing();
    // A(0) -> T(1) -> C(3), B(2) -> T(1): both payers share a payment-session store at T.
    let params = || ChannelParameters {
        public: true,
        node_a_funding_amount: HUGE_CKB_AMOUNT,
        node_b_funding_amount: HUGE_CKB_AMOUNT,
        ..Default::default()
    };
    let (nodes, _) = create_n_nodes_network_with_params(
        &[((0, 1), params()), ((2, 1), params()), ((1, 3), params())],
        4,
        None,
    )
    .await;
    let [node_a, node_t, node_b, node_c] = nodes.try_into().expect("4 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;
    wait_until_node_supports_trampoline_routing(&node_b, &node_t).await;
    let amount = 1_000;
    let (invoice, _) = node_c.gen_basic_invoice(amount);
    let command = |invoice: String| SendPaymentCommand {
        invoice: Some(invoice),
        max_fee_amount: Some(amount),
        trampoline_hops: Some(vec![node_t.get_public_key()]),
        ..Default::default()
    };
    let first = node_a
        .send_payment(command(invoice.to_string()))
        .await
        .expect("first payer starts");
    node_a.wait_until_success(first.payment_hash).await;

    let second = node_b
        .send_payment(command(invoice.to_string()))
        .await
        .expect("second payer starts");
    let failed = tokio::time::timeout(
        Duration::from_secs(15),
        node_b.wait_until_failed(second.payment_hash),
    )
    .await;
    assert!(
        failed.is_ok(),
        "second payment must fail promptly, current status: {:?}",
        node_b.get_payment_result(second.payment_hash).await.status
    );
    assert_eq!(
        node_b
            .get_payment_result(second.payment_hash)
            .await
            .failed_error_code,
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
    );
    assert_eq!(
        node_t.get_payment_result(first.payment_hash).await.status,
        PaymentStatus::Success,
        "rejecting a duplicate must preserve the original successful payment"
    );
    let (fresh, _) = node_c.gen_basic_invoice(amount);
    let retry = node_b
        .send_payment(command(fresh.to_string()))
        .await
        .expect("duplicate rejection must not disable the trampoline route");
    node_b.wait_until_success(retry.payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_race_same_invoice() {
    init_tracing();

    let channels_params = vec![
        (
            (0, 1), // A -> T1
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (2, 3), // B -> T2
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (1, 4), // T1 -> C
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (3, 4), // T2 -> C
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
    ];

    // 5 nodes: A(0), T1(1), B(2), T2(3), C(4)
    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 5, None).await;
    let [node_a, node_t1, node_b, node_t2, node_c] = nodes.try_into().expect("5 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t1).await;
    wait_until_node_supports_trampoline_routing(&node_b, &node_t2).await;

    // C creates invoice
    let amount = 1000;
    let (invoice, _preimage) = node_c.gen_basic_invoice(amount);
    let invoice_str = invoice.to_string();

    debug!("Invoice created: {}", invoice_str);

    // Helper to wait for outcome
    async fn get_outcome(node: &NetworkNode, payment_hash: Hash256) -> String {
        let start = std::time::Instant::now();
        loop {
            if start.elapsed().as_secs() > 10 {
                return "timeout".to_string();
            }
            let res = node.get_payment_result(payment_hash).await;
            match res.status {
                PaymentStatus::Success => return "success".to_string(),
                PaymentStatus::Failed => return "failure".to_string(),
                _ => {}
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
    }

    let t1_pk = node_t1.get_public_key();
    let t2_pk = node_t2.get_public_key();

    // A pays
    let invoice_a = invoice_str.clone();
    let future_a = async {
        let res = node_a
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice_a),
                max_fee_amount: Some(amount),
                trampoline_hops: Some(vec![t1_pk]),
                ..Default::default()
            })
            .await;

        match res {
            Ok(pc) => get_outcome(&node_a, pc.payment_hash).await,
            Err(_) => "send_error".to_string(),
        }
    };

    // B pays
    let invoice_b = invoice_str.clone();
    let future_b = async {
        let res = node_b
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice_b),
                max_fee_amount: Some(amount),
                trampoline_hops: Some(vec![t2_pk]),
                ..Default::default()
            })
            .await;

        match res {
            Ok(pc) => get_outcome(&node_b, pc.payment_hash).await,
            Err(_) => "send_error".to_string(),
        }
    };

    let (outcome_a, outcome_b) = tokio::join!(future_a, future_b);

    debug!("A outcome: {}, B outcome: {}", outcome_a, outcome_b);

    // One must succeed, one must fail
    // Possible states: (success, failure) or (failure, success)
    let success =
        (if outcome_a == "success" { 1 } else { 0 }) + (if outcome_b == "success" { 1 } else { 0 });
    let failure =
        (if outcome_a == "failure" { 1 } else { 0 }) + (if outcome_b == "failure" { 1 } else { 0 });

    assert_eq!(success, 1, "Exactly one should succeed");
    assert_eq!(failure, 1, "Exactly one should fail");

    let (failed_node, failed_trampoline) = if outcome_a == "failure" {
        (&node_a, t1_pk)
    } else {
        (&node_b, t2_pk)
    };
    let (fresh_invoice, _) = node_c.gen_basic_invoice(amount);
    let res = failed_node
        .send_payment(SendPaymentCommand {
            invoice: Some(fresh_invoice.to_string()),
            max_fee_amount: Some(amount),
            trampoline_hops: Some(vec![failed_trampoline]),
            ..Default::default()
        })
        .await;
    assert!(
        res.is_ok(),
        "duplicate invoice failure must not penalize trampoline route: {res:?}"
    );
    failed_node
        .wait_until_success(res.unwrap().payment_hash)
        .await;
}

#[tokio::test]
async fn test_trampoline_routing_failure_invalid_payment_secret() {
    init_tracing();
    // A -> T -> B
    // A uses an invoice with incorrect payment secret for B.
    // B should reject the payment.

    let channels_params = vec![
        (
            (0, 1), // A -> T
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
        (
            (1, 2), // T -> B
            ChannelParameters {
                public: true,
                node_a_funding_amount: HUGE_CKB_AMOUNT,
                node_b_funding_amount: HUGE_CKB_AMOUNT,
                ..Default::default()
            },
        ),
    ];

    let (nodes, _) = create_n_nodes_network_with_params(&channels_params, 3, None).await;
    let [node_a, node_t, node_b] = nodes.try_into().expect("3 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;
    wait_until_node_supports_trampoline_routing(&node_b, &node_t).await;

    // 1. Create correct invoice on B with explicit secret
    let amount = 1000;
    let preimage = gen_rand_sha256_hash();
    let secret_real = gen_rand_sha256_hash();
    let invoice_real = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payment_secret(secret_real)
        .payee_pub_key(node_b.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_b.private_key.0))
        .unwrap();
    node_b.insert_invoice(invoice_real.clone(), Some(preimage));

    // 2. Create fake invoice (same preimage/hash, different secret)
    let secret_fake = gen_rand_sha256_hash();
    let invoice_fake = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payment_secret(secret_fake)
        .payee_pub_key(node_b.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_b.private_key.0))
        .unwrap();

    // Verify secrets are different
    assert_ne!(secret_real, secret_fake);

    // 3. A sends using fake invoice
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_fake.to_string()),
            max_fee_amount: Some(amount),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    // 4. Expect failure
    node_a.wait_until_failed(payment_hash).await;
    let result = node_a.get_payment_result(payment_hash).await;
    let err = result.failed_error.expect("should fail");

    debug!("Payment failed as expected: {:?}", err);
}

#[cfg(not(target_arch = "wasm32"))]
#[tokio::test]
async fn test_trampoline_node_restart() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // Note: Use large amounts to ensure capacity.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 1000000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 1000000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;

    let [node_a, mut node_b, node_c] = nodes.try_into().expect("3 nodes");
    let upstream_balance = node_b.get_local_balance_from_channel(channels[0]);
    let downstream_balance = node_b.get_local_balance_from_channel(channels[1]);

    // Wait until A learns B (public channel).
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // Create an invoice on C.
    // Use a large timeout so we have time to restart B.
    let amount: u128 = 10000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payee_pub_key(node_c.get_public_key().into())
        .expiry_time(Duration::from_secs(3600)) // 1 hour
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build invoice");

    // We insert invoice but NOT the preimage yet.
    // This allows C to receive the HTLC but hold it (unable to settle).
    let _ = node_c.store.insert_invoice(invoice.clone(), None);

    // Initial Payment A -> B -> C
    let payment_command = SendPaymentCommand {
        invoice: Some(invoice.to_string()),
        max_fee_amount: Some(5000),
        trampoline_hops: Some(vec![node_b.get_public_key()]),
        ..Default::default()
    };

    let res = node_a.send_payment(payment_command).await;
    assert!(res.is_ok());
    let payment_hash = res.unwrap().payment_hash;

    debug!("Payment started: {:?}", payment_hash);

    // Helper to wait for C to have a pending received TLC.
    async fn wait_for_received_tlc(node: &NetworkNode, payment_hash: Hash256) {
        let now = std::time::Instant::now();
        while now.elapsed().as_secs() < 10 {
            let mut found = false;
            // Accessing hold tlcs for the node (final node)
            for (ph, _) in node.store.get_node_hold_tlcs() {
                if ph == payment_hash {
                    found = true;
                    break;
                }
            }
            if found {
                return;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
        }
        panic!("Timed out waiting for received TLC on node C");
    }

    wait_for_received_tlc(&node_c, payment_hash).await;
    debug!("Node C received HTLC. Stopping Node B.");
    let upstream_amount = node_b
        .get_channel_actor_state(channels[0])
        .tlc_state
        .get(&TLCId::Received(0))
        .expect("committed upstream TLC")
        .amount;

    // Restart B
    node_b.restart().await;
    debug!("Node B restarted.");
    let upstream_actor = node_b
        .get_channel_actor(channels[0])
        .await
        .expect("restored channel actor");
    ractor::call_t!(
        upstream_actor,
        |reply| ChannelActorMessage::Command(ChannelCommand::TestBarrier(reply)),
        5000
    )
    .expect("recovery finishes before inspecting the upstream TLC");
    let restored = node_b.get_channel_actor_state(channels[0]);
    assert!(
        restored.retryable_tlc_operations.is_empty(),
        "recovery must not enqueue a failure for the trampoline-owned TLC"
    );
    assert!(
        restored
            .tlc_state
            .get(&TLCId::Received(0))
            .expect("upstream TLC remains pending")
            .removed_reason
            .is_none(),
        "do not race a synthetic fail against the later legitimate fulfill"
    );

    // Wait for channels to be ready/active again.
    // We can assume after connect_to, channel re-establishment kicks in.
    let start = std::time::Instant::now();
    loop {
        let channels = node_b.store.get_channel_states(None);
        let ready_count = channels
            .iter()
            .filter(|(_, _, state)| matches!(*state, crate::fiber::ChannelState::ChannelReady))
            .count();
        if ready_count == 2 {
            break;
        }
        if start.elapsed().as_secs() > 10 {
            panic!(
                "Timeout waiting for channels ready. Expected 2, found {}",
                ready_count
            );
        }
        tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    }

    debug!("Inserting preimage to Node C to finish payment.");
    // Now give C the preimage.
    node_c.store.insert_preimage(payment_hash, preimage);

    // Trigger C to settle.
    node_c
        .network_actor
        .send_message(NetworkActorMessage::new_command(
            FiberActorCommand::SettleReceivedHoldTlcSet(payment_hash),
        ))
        .expect("Failed to send settle command");

    debug!("Waiting for success on Node A...");
    // Wait for A to succeed.
    node_a.wait_until_payment_finished(payment_hash).await;
    wait_until_timeout(5000, || {
        node_b.get_local_balance_from_channel(channels[0]) == upstream_balance + upstream_amount
            && node_b.get_local_balance_from_channel(channels[1]) == downstream_balance - amount
    })
    .await;
}

#[tokio::test]
async fn test_trampoline_success_settlement_recovers_after_restart() {
    init_tracing();

    let (nodes, _) = create_n_nodes_network_with_visibility(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 1_000_000, HUGE_CKB_AMOUNT),
                true,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1_000_000, HUGE_CKB_AMOUNT),
                false,
            ),
        ],
        3,
    )
    .await;
    let [mut node_a, mut node_t, mut node_c] = nodes.try_into().expect("3 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;
    set_test_trampoline_settlement_paused(&node_t, true).await;

    let (invoice, _) = node_c.gen_basic_invoice(10_000);
    let payment_hash = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("start trampoline payment")
        .payment_hash;

    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Success)
    })
    .await;
    assert_eq!(
        node_a
            .store
            .get_payment_session(payment_hash)
            .expect("payer payment session")
            .status,
        PaymentStatus::Inflight
    );
    let previous_tlc = *node_t
        .store
        .get_payment_session(payment_hash)
        .expect("trampoline payment session")
        .request
        .trampoline_context
        .as_ref()
        .and_then(|context| context.previous_tlcs.first())
        .expect("upstream trampoline TLC");
    assert!(node_t
        .store
        .get_channel_actor_state(&previous_tlc.prev_channel_id)
        .and_then(|state| {
            state
                .tlc_state
                .get(&TLCId::Received(previous_tlc.prev_tlc_id))
                .cloned()
        })
        .is_some_and(|tlc| tlc.removed_reason.is_none()));

    node_t.restart().await;
    node_a.connect_to(&mut node_t).await;
    node_c.connect_to(&mut node_t).await;
    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_channel_states(None)
            .iter()
            .filter(|(_, _, state)| matches!(state, crate::fiber::ChannelState::ChannelReady))
            .count()
            == 2
    })
    .await;
    node_a.wait_until_success(payment_hash).await;
    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_channel_actor_state(&previous_tlc.prev_channel_id)
            .and_then(|state| {
                state
                    .tlc_state
                    .get(&TLCId::Received(previous_tlc.prev_tlc_id))
                    .cloned()
            })
            .is_none_or(|tlc| tlc.removed_reason.is_some())
    })
    .await;

    // A second restart re-discovers the final session, but the settled upstream TLC is skipped.
    node_t.restart().await;
    node_a.connect_to(&mut node_t).await;
    node_c.connect_to(&mut node_t).await;
    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_channel_states(None)
            .iter()
            .filter(|(_, _, state)| matches!(state, crate::fiber::ChannelState::ChannelReady))
            .count()
            == 2
    })
    .await;
    let upstream_state = node_t
        .store
        .get_channel_actor_state(&previous_tlc.prev_channel_id)
        .expect("upstream channel state");
    assert!(!upstream_state
        .retryable_tlc_operations
        .iter()
        .any(|operation| matches!(
            operation,
            RetryableTlcOperation::RemoveTlc(TLCId::Received(tlc_id), _)
                if *tlc_id == previous_tlc.prev_tlc_id
        )));
    node_a.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_failure_settlement_recovers_after_restart() {
    init_tracing();

    let channels = vec![(
        (0, 1),
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )];
    let (nodes, _) = create_n_nodes_network_with_params(&channels, 3, None).await;
    let [mut node_a, mut node_t, node_b] = nodes.try_into().expect("3 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;
    set_test_trampoline_settlement_paused(&node_t, true).await;

    let (invoice, _) = node_b.gen_basic_invoice(10_000);
    let payment_hash = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("start trampoline payment")
        .payment_hash;

    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Failed)
    })
    .await;
    assert_eq!(
        node_a
            .store
            .get_payment_session(payment_hash)
            .expect("payer payment session")
            .status,
        PaymentStatus::Inflight
    );

    node_t.restart().await;
    node_a.connect_to(&mut node_t).await;
    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_channel_states(None)
            .iter()
            .filter(|(_, _, state)| matches!(state, crate::fiber::ChannelState::ChannelReady))
            .count()
            == 1
    })
    .await;
    node_a.wait_until_failed(payment_hash).await;
}

#[tokio::test]
async fn test_buffered_trampoline_failure_uses_request_not_same_hash_session() {
    init_tracing();

    let channels = vec![(
        (0, 1),
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )];
    let (nodes, _) = create_n_nodes_network_with_params(&channels, 3, None).await;
    let [node_a, node_t, node_b] = nodes.try_into().expect("3 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;
    set_test_trampoline_settlement_paused(&node_t, true).await;

    let (invoice, _) = node_b.gen_basic_invoice(10_000);
    let payment_hash = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5_000),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("start trampoline payment")
        .payment_hash;

    wait_until_async_timeout(|| async {
        node_t
            .store
            .get_payment_session(payment_hash)
            .is_some_and(|session| session.status == PaymentStatus::Failed)
    })
    .await;
    assert_eq!(
        node_a
            .store
            .get_payment_session(payment_hash)
            .expect("payer payment session")
            .status,
        PaymentStatus::Inflight
    );

    let session = node_t.store.get_payment_session(payment_hash).unwrap();
    let data = &session.request;
    let context = data.trampoline_context.as_ref().unwrap();
    let request = TrampolineForwardingRequest {
        payment_hash,
        next_node_id: data.target_pubkey,
        amount_to_forward: data.amount,
        hash_algorithm: context.hash_algorithm,
        build_max_fee_amount: data.max_fee_amount.unwrap_or_default(),
        tlc_expiry_delta: data.final_tlc_expiry_delta,
        tlc_expiry_limit: data.tlc_expiry_limit,
        max_parts: data.max_parts,
        udt_type_script: data.udt_type_script.clone(),
        remaining_trampoline_onion: context.remaining_trampoline_onion.clone(),
        previous_tlc: context.previous_tlcs[0],
        max_outgoing_tlc_expiry: context.max_outgoing_tlc_expiry.unwrap(),
    };

    // Even a corrupt same-hash session must not supply the hosted execution's
    // upstream identity or shared secret. Only the delivery request is authoritative.
    let mut invalid_session = session.clone();
    invalid_session
        .request
        .trampoline_context
        .as_mut()
        .unwrap()
        .previous_tlcs[0]
        .shared_secret = None;
    node_t.store.insert_payment_session(invalid_session);
    let mut invalid_request = request.clone();
    invalid_request.previous_tlc.shared_secret = None;
    let result = call!(node_t.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::FailBufferedTrampoline {
            request: invalid_request,
            reason: "buffer deadline expired".to_string(),
            error_code: TlcErrorCode::PermanentNodeFailure,
            reply,
        })
    })
    .unwrap();
    assert!(
        result.is_err(),
        "must propagate upstream settlement failure"
    );
    assert_eq!(
        node_a
            .store
            .get_payment_session(payment_hash)
            .unwrap()
            .status,
        PaymentStatus::Inflight
    );
    let unrelated =
        bincode::serialize(&node_t.store.get_payment_session(payment_hash).unwrap()).unwrap();

    let first_result = call!(node_t.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::FailBufferedTrampoline {
            request: request.clone(),
            reason: "buffer deadline expired".to_string(),
            error_code: TlcErrorCode::PermanentNodeFailure,
            reply,
        })
    })
    .unwrap();
    match first_result {
        Ok(settled) => assert!(settled),
        Err(err) => assert!(
            err.contains("awaiting channel persistence"),
            "unexpected FailBufferedTrampoline error: {err}"
        ),
    }
    node_a.wait_until_failed(payment_hash).await;

    let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(5);
    loop {
        let result = call!(node_t.network_actor, |reply| {
            NetworkActorMessage::new_command(FiberActorCommand::FailBufferedTrampoline {
                request: request.clone(),
                reason: "buffer deadline expired".to_string(),
                error_code: TlcErrorCode::PermanentNodeFailure,
                reply,
            })
        })
        .unwrap();
        match result {
            Ok(settled) => {
                assert!(settled);
                break;
            }
            Err(err)
                if err.contains("awaiting channel persistence")
                    && tokio::time::Instant::now() < deadline =>
            {
                tokio::time::sleep(tokio::time::Duration::from_millis(20)).await;
            }
            Err(err) => panic!("FailBufferedTrampoline failed before reconciling: {err}"),
        }
    }
    assert!(call!(node_t.network_actor, |reply| {
        NetworkActorMessage::new_command(FiberActorCommand::FailBufferedTrampoline {
            request: request.clone(),
            reason: "buffer deadline expired".to_string(),
            error_code: TlcErrorCode::PermanentNodeFailure,
            reply,
        })
    })
    .unwrap()
    .unwrap());
    assert_eq!(
        bincode::serialize(&node_t.store.get_payment_session(payment_hash).unwrap()).unwrap(),
        unrelated
    );
}

#[tokio::test]
async fn test_trampoline_forward_invalid_onion_payload_missing_context() {
    init_tracing();

    // Create 2 nodes with 1 channel so we have a valid previous channel for forwarding check.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;
    let node = &nodes[0];
    let next_node_pubkey = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();

    fn gen_rand_session_key() -> crate::fiber::Privkey {
        let mut rng = rand::rng();
        let mut key = [0u8; 32];
        rng.fill(&mut key);
        key.into()
    }

    // 1. Construct a Trampoline Onion with Forward payload but no next hop (single hop).
    let hop_data = TrampolineHopPayload::Forward {
        next_node_id: next_node_pubkey,
        amount_to_forward: 1000,
        build_max_fee_amount: 1000,
        tlc_expiry_delta: 100,
        tlc_expiry_limit: 5000,
        max_parts: None,
        hash_algorithm: HashAlgorithm::Sha256,
    };

    let session_key = gen_rand_session_key();
    let trampoline_packet = TrampolineOnionPacket::create(
        session_key,
        vec![node.pubkey],
        vec![hop_data],
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("build trampoline");

    // 2. Prepare the PeeledPaymentOnionPacket
    let mut current_hop = CurrentPaymentHopData {
        amount: 2000,
        expiry: 5000,
        payment_preimage: None,
        hash_algorithm: HashAlgorithm::Sha256,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop.set_trampoline_onion(trampoline_packet.into_bytes());

    let peeled_onion = PeeledPaymentOnionPacket {
        current: current_hop,
        next: None,
        shared_secret: [0u8; 32],
    };

    let prev_tlc = PrevTlcInfo {
        prev_channel_id: channels[0],
        prev_tlc_id: 1, // arbitrary
        forwarding_fee: 0,
        shared_secret: None,
    };

    let command = SendOnionPacketCommand {
        upstream_tlc_key: None,
        peeled_onion_packet: peeled_onion,
        previous_tlc: Some(prev_tlc),
        payment_hash,
        attempt_id: Some(1),
    };

    // 3. Send the command to NetworkActor
    let (tx, rx) = tokio::sync::oneshot::channel();
    let port = ractor::RpcReplyPort::from(tx);
    let msg =
        NetworkActorMessage::new_command(FiberActorCommand::SendPaymentOnionPacket(command, port));

    node.network_actor.send_message(msg).expect("send message");

    let res = rx.await.expect("receive reply");

    assert!(res.is_err());
    let err = res.err().unwrap();

    // Expect InvalidOnionPayload because next onion is missing (it's the last hop) but payload is Forward.
    assert_eq!(err.error_code(), TlcErrorCode::InvalidOnionPayload);
}

#[tokio::test]
async fn test_trampoline_forward_invalid_amount_in_onion_packet() {
    init_tracing();

    // Create 2 nodes with 1 channel so we have a valid previous channel for forwarding check.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;
    let node = &nodes[0];
    let next_node_pubkey = gen_rand_fiber_public_key();
    let payment_hash = gen_rand_sha256_hash();

    fn gen_rand_session_key() -> crate::fiber::Privkey {
        let mut rng = rand::rng();
        let mut key = [0u8; 32];
        rng.fill(&mut key);
        key.into()
    }

    // 1. Construct a Trampoline Onion with Forward payload but no next hop (single hop).
    let hop_data = TrampolineHopPayload::Forward {
        next_node_id: next_node_pubkey,
        amount_to_forward: 1000,
        build_max_fee_amount: 1000,
        tlc_expiry_delta: 100,
        tlc_expiry_limit: 5000,
        max_parts: None,
        hash_algorithm: HashAlgorithm::Sha256,
    };

    let session_key = gen_rand_session_key();
    let trampoline_packet = TrampolineOnionPacket::create(
        session_key,
        vec![node.pubkey],
        vec![hop_data],
        Some(payment_hash.as_ref().to_vec()),
        SECP256K1,
    )
    .expect("build trampoline");

    // 2. Prepare the PeeledPaymentOnionPacket
    let mut current_hop = CurrentPaymentHopData {
        amount: 1100, // Invalid amount to build max_fee_amount
        expiry: 5000,
        payment_preimage: None,
        hash_algorithm: HashAlgorithm::Sha256,
        funding_tx_hash: Default::default(),
        custom_records: None,
    };
    current_hop.set_trampoline_onion(trampoline_packet.into_bytes());

    let peeled_onion = PeeledPaymentOnionPacket {
        current: current_hop,
        next: None,
        shared_secret: [0u8; 32],
    };

    let prev_tlc = PrevTlcInfo {
        prev_channel_id: channels[0],
        prev_tlc_id: 1, // arbitrary
        forwarding_fee: 0,
        shared_secret: None,
    };

    let command = SendOnionPacketCommand {
        upstream_tlc_key: None,
        peeled_onion_packet: peeled_onion,
        previous_tlc: Some(prev_tlc),
        payment_hash,
        attempt_id: Some(1),
    };

    // 3. Send the command to NetworkActor
    let (tx, rx) = tokio::sync::oneshot::channel();
    let port = ractor::RpcReplyPort::from(tx);
    let msg =
        NetworkActorMessage::new_command(FiberActorCommand::SendPaymentOnionPacket(command, port));

    node.network_actor.send_message(msg).expect("send message");

    let res = rx.await.expect("receive reply");

    assert!(res.is_err());
    let err = res.err().unwrap();

    // Expect InvalidOnionPayload because next onion is missing (it's the last hop) but payload is Forward.
    assert_eq!(err.error_code(), TlcErrorCode::InvalidOnionPayload);
}

#[tokio::test]
async fn test_trampoline_routing_mpp_last_hop() {
    init_tracing();

    // A --(public)--> B --(private, 2 channels)--> C
    // A sends to B (trampoline), B uses MPP to send to C.
    // Capacity A->B is large enough.
    // Capacity B->C is split across 2 channels, need MPP to fulfill large payment.

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 10_000_000_000, MIN_RESERVED_CKB),
                true,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1000000000, MIN_RESERVED_CKB),
                false,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1000000000, MIN_RESERVED_CKB),
                false,
            ),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    let node_b_channels = node_b.store.get_channel_states(None);
    debug!(
        "Node B: {:?} channels: {:?}",
        node_b.pubkey, node_b_channels
    );

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    // Use a larger amount than single channel capacity (1000000000) to force MPP
    let amount: u128 = 1500000000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .allow_trampoline_routing(true)
        .allow_mpp(true)
        .payee_pub_key(node_c.get_public_key().into())
        .description("mpp trampoline".to_string())
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0));
    debug!("Built invoice: {:?}", invoice);
    let invoice = invoice.expect("build invoice");

    error!("node_c pubkey: {:?}", node_c.get_public_key());
    node_c.insert_invoice(invoice.clone(), Some(preimage));
    let payment_hash = *invoice.payment_hash();

    // Node A sends to C via B (Trampoline)
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    node_a.wait_until_success(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_partial_mpp_preimage_settles_upstream() {
    init_tracing();

    // A funds one incoming TLC at B; B must split it across two channels to C.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 10_000_000_000, MIN_RESERVED_CKB),
                true,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1_000_000_000, MIN_RESERVED_CKB),
                false,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1_000_000_000, MIN_RESERVED_CKB),
                false,
            ),
        ],
        3,
    )
    .await;
    let [node_a, node_b, node_c] = nodes.try_into().expect("three nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    let amount = 1_500_000_000_u128;
    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::Sha256)
        .allow_trampoline_routing(true)
        .allow_mpp(true)
        .payee_pub_key(node_c.get_public_key().into())
        .description("partial MPP trampoline".to_string())
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("invoice");
    // A hold invoice keeps both shards pending so the test can model a malicious C.
    node_c.insert_invoice(invoice.clone(), None);

    let a_before = node_a.get_local_balance_from_channel(channels[0]);
    let b_before = channels
        .iter()
        .map(|id| node_b.get_local_balance_from_channel(*id))
        .sum::<u128>();
    let c_before = channels[1..]
        .iter()
        .map(|id| node_c.get_local_balance_from_channel(*id))
        .sum::<u128>();

    node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            max_parts: Some(2),
            ..Default::default()
        })
        .await
        .expect("send trampoline payment");

    wait_until_timeout(30_000, || {
        let held = node_c.store.get_payment_hold_tlcs(payment_hash);
        held.len() == 2
            && held.iter().all(|part| {
                node_c
                    .get_tlc(part.channel_id, TLCId::Received(part.tlc_id))
                    .is_some_and(|tlc| {
                        tlc.status == TlcStatus::Inbound(InboundTlcStatus::Committed)
                    })
            })
    })
    .await;
    let held = node_c.store.get_payment_hold_tlcs(payment_hash);
    assert_eq!(held.len(), 2);

    // C violates MPP: fail one committed shard, then reveal the preimage on
    // only the other. B may report a partial downstream failure, but A must pay.
    let failed = &held[0];
    let failed_tlc = node_c
        .get_tlc(failed.channel_id, TLCId::Received(failed.tlc_id))
        .expect("failed shard exists");
    call!(node_c.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: failed.channel_id,
                command: ChannelCommand::RemoveTlc(
                    RemoveTlcCommand {
                        id: failed.tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                            TlcErr::new(TlcErrorCode::InvoiceCancelled),
                            &failed_tlc.shared_secret,
                        )),
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("C network actor alive")
    .expect("fail one shard");

    let fulfilled = &held[1];
    call!(node_c.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: fulfilled.channel_id,
                command: ChannelCommand::RemoveTlc(
                    RemoveTlcCommand {
                        id: fulfilled.tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                            payment_preimage: preimage,
                        }),
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("C network actor alive")
    .expect("fulfill one shard");

    wait_until_timeout(30_000, || {
        node_a
            .get_payment_session(payment_hash)
            .is_some_and(|session| {
                session.status == PaymentStatus::Success
                    && node_a.get_local_balance_from_channel(channels[0]) < a_before
            })
    })
    .await;
    wait_until_timeout(30_000, || {
        channels[1..]
            .iter()
            .map(|id| node_c.get_local_balance_from_channel(*id))
            .sum::<u128>()
            > c_before
    })
    .await;
    let b_after = channels
        .iter()
        .map(|id| node_b.get_local_balance_from_channel(*id))
        .sum::<u128>();
    assert!(b_after >= b_before, "relay must not lose channel funds");
}

#[tokio::test]
async fn test_trampoline_success_drains_remaining_failure() {
    assert_trampoline_success_drains_remaining_tlc(false).await;
}

#[tokio::test]
async fn test_trampoline_success_survives_restart() {
    assert_trampoline_success_drains_remaining_tlc(true).await;
}

async fn assert_trampoline_success_drains_remaining_tlc(restart: bool) {
    init_tracing();

    // A funds one incoming TLC at B; B must split it across two channels to C.
    let specifications = [
        (
            (0, 1),
            (MIN_RESERVED_CKB + 10_000_000_000, MIN_RESERVED_CKB),
            true,
        ),
        (
            (1, 2),
            (MIN_RESERVED_CKB + 1_000_000_000, MIN_RESERVED_CKB),
            false,
        ),
        (
            (1, 2),
            (MIN_RESERVED_CKB + 1_000_000_000, MIN_RESERVED_CKB),
            false,
        ),
    ];
    let (nodes, channels) = create_n_nodes_network_with_visibility(&specifications, 3).await;
    let [node_a, mut node_b, mut node_c] = nodes.try_into().expect("three nodes");
    assert_v2_session_durable(&node_b.get_channel_actor_state(channels[0]));
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    let amount = 1_500_000_000_u128;
    let preimage = gen_rand_sha256_hash();
    let payment_hash: Hash256 = HashAlgorithm::Sha256.hash(preimage).into();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_hash(payment_hash)
        .hash_algorithm(HashAlgorithm::Sha256)
        .allow_trampoline_routing(true)
        .allow_mpp(true)
        .payee_pub_key(node_c.get_public_key().into())
        .description("partial MPP trampoline".to_string())
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("invoice");
    // A hold invoice keeps both shards pending so the test can model a malicious C.
    node_c.insert_invoice(invoice.clone(), None);

    let a_before = node_a.get_local_balance_from_channel(channels[0]);
    let b_before = channels
        .iter()
        .map(|id| node_b.get_local_balance_from_channel(*id))
        .sum::<u128>();
    let c_before = channels[1..]
        .iter()
        .map(|id| node_c.get_local_balance_from_channel(*id))
        .sum::<u128>();

    node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            max_parts: Some(2),
            ..Default::default()
        })
        .await
        .expect("send trampoline payment");

    wait_until_timeout(30_000, || {
        let held = node_c.store.get_payment_hold_tlcs(payment_hash);
        held.len() == 2
            && held.iter().all(|part| {
                node_c
                    .get_tlc(part.channel_id, TLCId::Received(part.tlc_id))
                    .is_some_and(|tlc| {
                        tlc.status == TlcStatus::Inbound(InboundTlcStatus::Committed)
                    })
            })
    })
    .await;
    let held = node_c.store.get_payment_hold_tlcs(payment_hash);
    assert_eq!(held.len(), 2);
    // C fails one shard before revealing the preimage. Hold its commitment exchange so B
    // still has an in-flight attempt when the other shard succeeds. Merely holding messages
    // without failing the TLC lets C's hold-invoice retry fulfill it as well.
    node_c
        .hold_next_fiber_messages(
            node_b.get_public_key(),
            held[0].channel_id,
            crate::fiber::network::TestFiberMessageKind::CommitmentOrAck,
            16,
        )
        .await;

    let failed = &held[0];
    let failed_tlc = node_c
        .get_tlc(failed.channel_id, TLCId::Received(failed.tlc_id))
        .expect("failed shard exists");
    call!(node_c.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: failed.channel_id,
                command: ChannelCommand::RemoveTlc(
                    RemoveTlcCommand {
                        id: failed.tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFail(TlcErrPacket::new(
                            TlcErr::new(TlcErrorCode::InvoiceCancelled),
                            &failed_tlc.shared_secret,
                        )),
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("C network actor alive")
    .expect("fail one shard");
    node_c.wait_for_held_fiber_messages(1).await;
    assert!(
        matches!(
            node_c
                .get_tlc(failed.channel_id, TLCId::Received(failed.tlc_id))
                .and_then(|tlc| tlc.removed_reason),
            Some(RemoveTlcReason::RemoveTlcFail(_))
        ),
        "the failed shard must be removed before the preimage is exposed"
    );
    let remaining = node_c.store.get_payment_hold_tlcs(payment_hash);
    assert_eq!(remaining.len(), 1, "only the other shard remains held");
    assert_eq!(
        (remaining[0].channel_id, remaining[0].tlc_id),
        (held[1].channel_id, held[1].tlc_id)
    );

    // Learn the proof while another real outgoing TLC is still committed.
    let fulfilled = &held[1];
    call!(node_c.network_actor, |rpc_reply| {
        NetworkActorMessage::new_command(FiberActorCommand::ControlFiberChannel(
            ChannelCommandWithId {
                channel_id: fulfilled.channel_id,
                command: ChannelCommand::RemoveTlc(
                    RemoveTlcCommand {
                        id: fulfilled.tlc_id,
                        reason: RemoveTlcReason::RemoveTlcFulfill(RemoveTlcFulfill {
                            payment_preimage: preimage,
                        }),
                    },
                    rpc_reply,
                ),
            },
        ))
    })
    .expect("C network actor alive")
    .expect("fulfill one shard");

    wait_until_timeout(30_000, || {
        node_a
            .get_payment_session(payment_hash)
            .is_some_and(|session| {
                session.status == PaymentStatus::Success
                    && node_a.get_local_balance_from_channel(channels[0]) < a_before
            })
    })
    .await;
    wait_until_timeout(30_000, || {
        node_b
            .get_payment_session(payment_hash)
            .is_some_and(|session| {
                session.status == PaymentStatus::Success
                    && session.attempts().any(|attempt| attempt.is_success())
                    && session.attempts().any(|attempt| attempt.is_inflight())
            })
    })
    .await;
    let attempts = node_b.store.get_attempts(payment_hash);
    assert_eq!(attempts.len(), 2);
    if restart {
        node_b.stop().await;
        node_c.discard_held_fiber_messages().await;
        node_b.start().await;
        assert_eq!(
            node_b.get_payment_result(payment_hash).await.status,
            PaymentStatus::Success
        );
    }

    let actor_name = format!(
        "Payment-{} Node({:?})",
        payment_hash,
        node_b.network_actor.get_name()
    );
    if !restart {
        assert!(
            ractor::registry::where_is(actor_name.clone()).is_some(),
            "payment actor is retained"
        );
    }
    if restart {
        node_b.connect_to(&mut node_c).await;
    } else {
        node_c.wait_for_held_fiber_messages(1).await;
        node_c.release_held_fiber_messages().await;
    }

    wait_until_timeout(30_000, || {
        node_b
            .get_payment_session(payment_hash)
            .is_some_and(|session| {
                session.status == PaymentStatus::Success
                    && session.attempts().all(|attempt| attempt.status.is_final())
            })
    })
    .await;
    wait_until_timeout(5_000, || {
        ractor::registry::where_is(actor_name.clone()).is_none()
    })
    .await;
    let settled = node_b.store.get_attempts(payment_hash);
    assert_eq!(
        settled.len(),
        attempts.len(),
        "no new attempt after payment success"
    );
    assert!(settled.iter().all(|attempt| attempt.status.is_final()));
    assert_eq!(
        settled
            .iter()
            .filter(|attempt| attempt.is_success())
            .count(),
        1
    );
    for attempt in &settled {
        assert_eq!(
            attempt.tried_times,
            attempts
                .iter()
                .find(|old| old.id == attempt.id)
                .unwrap()
                .tried_times
        );
    }
    wait_until_timeout(30_000, || {
        channels[1..]
            .iter()
            .map(|id| node_c.get_local_balance_from_channel(*id))
            .sum::<u128>()
            > c_before
    })
    .await;
    let b_after = channels
        .iter()
        .map(|id| node_b.get_local_balance_from_channel(*id))
        .sum::<u128>();
    assert!(b_after >= b_before, "relay must not lose channel funds");
}

#[tokio::test]
async fn test_trampoline_routing_invoice_not_allow_mpp_will_fail() {
    init_tracing();

    // A --(public)--> B --(private, 2 channels)--> C
    // A sends to B (trampoline), B uses MPP to send to C.
    // Capacity A->B is large enough.
    // Capacity B->C is split across 2 channels, need MPP to fulfill large payment.

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 10_000_000_000, MIN_RESERVED_CKB),
                true,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1000000000, MIN_RESERVED_CKB),
                false,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1000000000, MIN_RESERVED_CKB),
                false,
            ),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    let node_b_channels = node_b.store.get_channel_states(None);
    debug!(
        "Node B: {:?} channels: {:?}",
        node_b.pubkey, node_b_channels
    );

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    // Use a larger amount than single channel capacity (1000000000) to force MPP
    let amount: u128 = 1500000000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .allow_trampoline_routing(true)
        .allow_mpp(false) // NOT allowing MPP
        .payee_pub_key(node_c.get_public_key().into())
        .payment_secret(gen_rand_sha256_hash())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0));
    debug!("Built invoice: {:?}", invoice);
    let invoice = invoice.expect("build invoice");

    error!("node_c pubkey: {:?}", node_c.get_public_key());
    node_c.insert_invoice(invoice.clone(), Some(preimage));
    let payment_hash = *invoice.payment_hash();

    // Node A sends to C via B (Trampoline)
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(18030000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await;

    assert!(res.is_ok());
    node_a.wait_until_failed(payment_hash).await;
}

#[tokio::test]
async fn test_trampoline_routing_mpp_intermediate_hop_will_fail() {
    init_tracing();

    // A --(public)--> B --(private, 2 channels)--> C --(private)--> D
    // A -> B (Trampoline) -> C (Trampoline) -> D
    // Payment from B to C requires MPP.

    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            (
                (0, 1),
                (MIN_RESERVED_CKB + 10_000_000_000, MIN_RESERVED_CKB),
                true,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1000000000, MIN_RESERVED_CKB),
                false,
            ),
            (
                (1, 2),
                (MIN_RESERVED_CKB + 1000000000, MIN_RESERVED_CKB),
                false,
            ),
            (
                (2, 3),
                (MIN_RESERVED_CKB + 3000000000, MIN_RESERVED_CKB),
                false,
            ),
        ],
        4,
    )
    .await;

    let [node_a, node_b, node_c, node_d] = nodes.try_into().expect("4 nodes");

    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    let amount: u128 = 1500000000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payee_pub_key(node_d.get_public_key().into())
        .allow_mpp(true)
        .payment_secret(gen_rand_sha256_hash())
        .description("mpp trampoline intermediate".to_string())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_d.private_key.0))
        .expect("build invoice");
    node_d.insert_invoice(invoice.clone(), Some(preimage));
    // A specifies B and C as trampoline hops.
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_b.get_public_key(), node_c.get_public_key()]),
            ..Default::default()
        })
        .await;

    assert!(res.is_err());
    let err_msg = res.err().unwrap().to_string();
    assert!(
        err_msg.contains("trampoline_hops must contain only one hop when MPP is enabled"),
        "unexpected error: {err_msg}"
    );
}

#[tokio::test]
async fn test_trampoline_routing_dry_run_basic() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // Test that dry_run mode works correctly with trampoline routing.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    // Record initial balances
    let node_a_initial = node_a.get_local_balance_from_channel(channels[0]);
    let node_b_initial_a_side = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_initial_c_side = node_b.get_local_balance_from_channel(channels[1]);
    let node_c_initial = node_c.get_local_balance_from_channel(channels[1]);

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // Create an invoice on C.
    let amount: u128 = 1000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payee_pub_key(node_c.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build invoice");

    // First, do a dry run to check if the payment can be made
    let dry_run_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(251),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            dry_run: true,
            ..Default::default()
        })
        .await;

    assert!(dry_run_res.is_ok(), "Dry run should succeed");
    let dry_run_response = dry_run_res.unwrap();

    // Verify dry run response contains route information
    assert_eq!(dry_run_response.status, PaymentStatus::Created);

    debug!("Dry run response: {:?}", dry_run_response);

    assert!(
        !dry_run_response.routers.is_empty(),
        "Dry run should return route information"
    );

    // For trampoline routing, fee should be calculated correctly
    // The fee includes both trampoline service fee and routing fee
    assert_eq!(dry_run_response.fee, 251);

    // Verify that no payment session was created for dry run
    // (We don't need to check the payment_hash since dry_run doesn't persist)

    // Now do the actual payment to verify the route works
    node_c.insert_invoice(invoice.clone(), Some(preimage));

    let actual_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(251),
            max_fee_rate: Some(1000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            dry_run: false,
            ..Default::default()
        })
        .await;

    assert!(actual_res.is_ok(), "Actual payment should succeed");
    let actual_payment_hash = actual_res.unwrap().payment_hash;

    node_a
        .wait_until_payment_finished(actual_payment_hash)
        .await;

    // Verify the actual payment was processed successfully
    let final_payment = node_a.get_payment_result(actual_payment_hash).await;
    debug!("Final payment result: {:?}", final_payment);
    assert_eq!(final_payment.status, PaymentStatus::Success);
    assert_eq!(final_payment.fee, 251);

    // Verify balances after payment
    // Node A should have paid amount + fee = 1000 + 251 = 1251
    let node_a_final = node_a.get_local_balance_from_channel(channels[0]);
    let node_a_paid = node_a_initial - node_a_final;
    assert_eq!(node_a_paid, amount + 251, "Node A should pay amount + fee");
    debug!(
        "Node A paid: {} (amount: {}, fee: {})",
        node_a_paid, amount, 251
    );

    // Node C should have received exactly the amount (1000)
    let node_c_final = node_c.get_local_balance_from_channel(channels[1]);
    let node_c_received = node_c_final - node_c_initial;
    assert_eq!(
        node_c_received, amount,
        "Node C should receive exactly the amount"
    );
    debug!("Node C received: {}", node_c_received);

    // Node B (trampoline node) should have earned the fee
    // B's balance on A side should increase by what A paid
    let node_b_final_a_side = node_b.get_local_balance_from_channel(channels[0]);
    let node_b_received_from_a = node_b_final_a_side - node_b_initial_a_side;
    assert_eq!(
        node_b_received_from_a,
        amount + 251,
        "Node B should receive amount + fee from A"
    );

    // B's balance on C side should decrease by what C received
    let node_b_final_c_side = node_b.get_local_balance_from_channel(channels[1]);
    let node_b_paid_to_c = node_b_initial_c_side - node_b_final_c_side;
    assert_eq!(
        node_b_paid_to_c, amount,
        "Node B should pay exactly amount to C"
    );

    // Node B's net gain should be the fee (received from A - paid to C)
    let node_b_net_gain = node_b_received_from_a - node_b_paid_to_c;
    assert_eq!(node_b_net_gain, 251, "Node B should earn the fee");
    debug!(
        "Node B earned fee: {} (received: {}, paid: {})",
        node_b_net_gain, node_b_received_from_a, node_b_paid_to_c
    );
}

#[tokio::test]
async fn test_trampoline_routing_dry_run_get_default_fee() {
    init_tracing();

    // A --(public)--> B --(private)--> C
    // Test that dry_run mode works correctly with trampoline routing.
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;

    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // Create an invoice on C.
    let amount: u128 = 1000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payee_pub_key(node_c.get_public_key().into())
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build invoice");

    // First, do a dry run to check if the payment can be made
    let dry_run_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            dry_run: true,
            ..Default::default()
        })
        .await;

    assert!(dry_run_res.is_ok(), "Dry run should succeed");
    let dry_run_response = dry_run_res.unwrap();

    // Verify dry run response contains route information
    assert_eq!(dry_run_response.status, PaymentStatus::Created);

    debug!("Dry run response: {:?}", dry_run_response);

    assert!(
        !dry_run_response.routers.is_empty(),
        "Dry run should return route information"
    );

    // For trampoline routing, fee should be calculated correctly
    // The fee includes both trampoline service fee and routing fee
    let dry_run_fee = dry_run_response.fee;
    debug!("Dry run fee: {}", dry_run_fee);
    assert!(dry_run_fee > 0, "Fee should be greater than 0");

    // Verify that no payment session was created for dry run
    // (We don't need to check the payment_hash since dry_run doesn't persist)

    // Now do the actual payment using the dry_run fee as max_fee_amount
    // The dry_run fee should be sufficient for the actual payment
    node_c.insert_invoice(invoice.clone(), Some(preimage));

    let actual_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(dry_run_fee),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            dry_run: false,
            ..Default::default()
        })
        .await;

    assert!(actual_res.is_ok(), "Actual payment should succeed");
    let actual_payment_hash = actual_res.unwrap().payment_hash;

    node_a
        .wait_until_payment_finished(actual_payment_hash)
        .await;

    // Verify the actual payment was processed successfully
    let final_payment = node_a.get_payment_result(actual_payment_hash).await;
    debug!("Final payment result: {:?}", final_payment);
    assert_eq!(final_payment.status, PaymentStatus::Success);
    assert_eq!(final_payment.fee, dry_run_fee);
}

#[tokio::test]
async fn test_trampoline_mpp_with_oneway() {
    init_tracing();

    let amount_1000_ckb = 1000 * 100_000_000;
    let amount_5000_ckb = 5000 * 100_000_000;

    let (nodes, _channels) = create_n_nodes_network_with_params(
        &[
            // fiber1 -> fiber2: 1000 CKB, one-way, private
            (
                (0, 1),
                ChannelParameters {
                    public: false,
                    one_way: true,
                    node_a_funding_amount: amount_1000_ckb,
                    node_b_funding_amount: amount_1000_ckb,
                    ..Default::default()
                },
            ),
            // fiber1 -> fiber2: 1000 CKB, public
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: amount_1000_ckb,
                    node_b_funding_amount: amount_1000_ckb,
                    ..Default::default()
                },
            ),
            // fiber2 -> fiber3: 1000 CKB, private
            (
                (1, 2),
                ChannelParameters {
                    public: false,
                    node_a_funding_amount: amount_1000_ckb,
                    node_b_funding_amount: amount_1000_ckb,
                    ..Default::default()
                },
            ),
            // fiber2 -> fiber4: 1000 CKB, public
            (
                (1, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: amount_1000_ckb,
                    node_b_funding_amount: amount_1000_ckb,
                    ..Default::default()
                },
            ),
            // fiber2 -> fiber3: 1000 CKB, public
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: amount_1000_ckb,
                    node_b_funding_amount: amount_1000_ckb,
                    ..Default::default()
                },
            ),
            // fiber3 -> fiber4: 1000 CKB, public
            (
                (2, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: amount_1000_ckb,
                    node_b_funding_amount: amount_1000_ckb,
                    ..Default::default()
                },
            ),
            // fiber1 -> fiber4: 5000 CKB, public
            (
                (0, 3),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: amount_5000_ckb,
                    node_b_funding_amount: amount_5000_ckb,
                    ..Default::default()
                },
            ),
        ],
        4,
        None,
    )
    .await;

    let [node1, node2, _node3, node4] = nodes.try_into().expect("4 nodes");

    // Wait until node1 learns node2 supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node1, &node2).await;

    async fn run_with_hash_algo(
        node1: &NetworkNode,
        node2: &NetworkNode,
        node4: &NetworkNode,
        hash_algo: HashAlgorithm,
    ) {
        let invoice_amount = 1001 * 10_000_000;
        let preimage = gen_rand_sha256_hash();
        let invoice = InvoiceBuilder::new(Currency::Fibd)
            .amount(Some(invoice_amount))
            .payment_preimage(preimage)
            .payment_secret(gen_rand_sha256_hash())
            .hash_algorithm(hash_algo)
            .payee_pub_key(node4.get_public_key().into())
            .allow_mpp(true)
            .allow_trampoline_routing(true)
            .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node4.private_key.0))
            .expect("build invoice");
        node4.insert_invoice(invoice.clone(), Some(preimage));

        let res = node1
            .send_payment(SendPaymentCommand {
                invoice: Some(invoice.to_string()),
                trampoline_hops: Some(vec![node2.get_public_key()]),
                ..Default::default()
            })
            .await;

        assert!(
            res.is_ok(),
            "Payment should be initiated successfully: {:?}",
            res.err()
        );
        let payment_hash = res.unwrap().payment_hash;
        node1.wait_until_success(payment_hash).await;
    }

    run_with_hash_algo(&node1, &node2, &node4, HashAlgorithm::CkbHash).await;
    run_with_hash_algo(&node1, &node2, &node4, HashAlgorithm::Sha256).await;
}

#[tokio::test]
async fn test_trampoline_routing_with_self_payment_should_fail() {
    init_tracing();

    // Create a simple network with 2 nodes
    let (nodes, _channels) = create_n_nodes_network_with_visibility(
        &[((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true)],
        2,
    )
    .await;

    let [node_a, node_b] = nodes.try_into().expect("2 nodes");

    // Wait until A learns B supports trampoline routing.
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    let amount: u128 = 1000;

    // Try to send payment to self with trampoline routing enabled
    // This should fail with validation error
    let res = node_a
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(node_a.get_public_key()),
            amount: Some(amount),
            allow_self_payment: true,
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            max_fee_amount: Some(500),
            keysend: Some(true),
            ..Default::default()
        })
        .await;

    let err_msg = res.err().unwrap();
    assert!(
        err_msg.contains("allow_self_payment cannot be enabled with trampoline routing"),
        "Expected error, got: {}",
        err_msg
    );
}

#[tokio::test]
async fn test_trampoline_forward_marker_lifecycle() {
    init_tracing();

    // A --(public)--> T --(public)--> C; B is isolated.
    // T must release the forward marker for both a successful forward to C
    // and a failed forward to B.
    let (nodes, channels) = create_n_nodes_network_with_params(
        &[
            (
                (0, 1),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
            (
                (1, 2),
                ChannelParameters {
                    public: true,
                    node_a_funding_amount: HUGE_CKB_AMOUNT,
                    node_b_funding_amount: HUGE_CKB_AMOUNT,
                    ..Default::default()
                },
            ),
        ],
        4,
        None,
    )
    .await;
    let channel_at = channels[0];
    let [node_a, node_t, node_c, node_b] = nodes.try_into().expect("4 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_t).await;

    let (invoice_to_c, _) = node_c.gen_basic_invoice(1000);
    let success = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_to_c.to_string()),
            max_fee_amount: Some(500),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("send successful trampoline payment");
    node_a.wait_until_success(success.payment_hash).await;

    let (invoice_to_b, _) = node_b.gen_basic_invoice(1000);
    let failure = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice_to_b.to_string()),
            max_fee_amount: Some(1000),
            trampoline_hops: Some(vec![node_t.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("send failing trampoline payment");
    node_a.wait_until_failed(failure.payment_hash).await;

    // The successful forward leaves the channel on fulfillment. Any failed
    // TLC that has already been pruned must have released its marker too.
    wait_until(|| {
        node_t
            .get_channel_actor_state(channel_at)
            .tlc_state
            .received_tlcs
            .tlcs
            .iter()
            .all(|tlc| tlc.payment_hash != success.payment_hash)
    })
    .await;
    let state = node_t.get_channel_actor_state(channel_at);
    let stale: Vec<_> = state
        .waiting_forward_tlc_tasks
        .keys()
        .filter(|tlc_id| state.tlc_state.get(tlc_id).is_none())
        .collect();
    assert!(
        stale.is_empty(),
        "removed trampoline forwards must release markers: {stale:?}"
    );
}

#[tokio::test]
async fn test_trampoline_fulfill_does_not_settle_forwarder_invoice() {
    init_tracing();

    // A --(public)--> B --(private)--> C; B is the trampoline hop.
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 100000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;
    let channel_ab = channels[0];
    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // Negative control: a forwarded TLC must not settle B's own invoice.
    let amount: u128 = 1000;
    let preimage = gen_rand_sha256_hash();
    let forwarded_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .allow_trampoline_routing(true)
        .payee_pub_key(node_c.get_public_key().into())
        .expiry_time(Duration::from_secs(3600))
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build forwarded invoice");
    node_c.insert_invoice(forwarded_invoice.clone(), None);
    let forwarded_hash = *forwarded_invoice.payment_hash();

    node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(forwarded_invoice.to_string()),
            max_fee_amount: Some(500),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("send trampoline payment");
    wait_until(|| node_c.store.get_payment_hold_tlcs(forwarded_hash).len() == 1).await;

    let local_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_hash(forwarded_hash)
        .payee_pub_key(node_b.get_public_key().into())
        .expiry_time(Duration::from_secs(3600))
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_b.private_key.0))
        .expect("build local invoice");
    node_b.insert_invoice(local_invoice, None);

    node_c
        .settle_invoice(&forwarded_hash, preimage)
        .await
        .expect("settle forwarded invoice");
    node_a.wait_until_success(forwarded_hash).await;
    wait_for_tlc_sync(&node_a, &node_b, channel_ab, 0).await;

    assert_eq!(
        node_b.get_invoice_status(&forwarded_hash),
        Some(crate::invoice::CkbInvoiceStatus::Open),
        "a forwarded TLC must not settle B's own invoice"
    );
    assert!(
        node_b
            .get_channel_actor_state(channel_ab)
            .waiting_forward_tlc_tasks
            .is_empty(),
        "settled trampoline forward must drop its marker"
    );

    // Positive control: a direct final-hop payment still settles B's invoice.
    let (direct_invoice, _) = node_b.gen_basic_invoice(1000);
    let direct_hash = *direct_invoice.payment_hash();
    let direct = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(direct_invoice.to_string()),
            max_fee_amount: Some(500),
            ..Default::default()
        })
        .await
        .expect("send direct payment");
    node_a.wait_until_success(direct.payment_hash).await;
    assert_eq!(
        node_b.get_invoice_status(&direct_hash),
        Some(crate::invoice::CkbInvoiceStatus::Paid),
        "a direct final-hop payment must still settle B's invoice"
    );
}

/// Stores a hold invoice (no preimage) for `payment_hash` on `node`.
fn insert_local_hold_invoice(
    node: &NetworkNode,
    payment_hash: Hash256,
    amount: u128,
    udt_type_script: Option<ckb_types::packed::Script>,
    expiry: Duration,
) {
    let mut builder = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_hash(payment_hash)
        .payee_pub_key(node.get_public_key().into())
        .expiry_time(expiry);
    if let Some(script) = udt_type_script {
        builder = builder.udt_type_script(script);
    }
    let invoice = builder
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node.private_key.0))
        .expect("build local invoice");
    node.insert_invoice(invoice, None);
}

/// A --(public)--> B --(private)--> C, where C holds the forwarded TLC with a hold invoice and
/// B stores its own invoice (set up by `insert_local_invoice`) for the same payment hash. B is
/// only forwarding, so it must keep A's TLC until C resolves its TLC, whatever B's invoice
/// says. Failing A's TLC early would make B pay C with nothing to claim from A.
async fn assert_trampoline_forward_ignores_local_invoice(
    hold_at_payee_for: Duration,
    insert_local_invoice: impl FnOnce(&NetworkNode, Hash256, u128),
) {
    init_tracing();
    let (nodes, channels) = create_n_nodes_network_with_visibility(
        &[
            ((0, 1), (MIN_RESERVED_CKB + 1000000, HUGE_CKB_AMOUNT), true),
            ((1, 2), (MIN_RESERVED_CKB + 1000000, HUGE_CKB_AMOUNT), false),
        ],
        3,
    )
    .await;
    let [node_a, node_b, node_c] = nodes.try_into().expect("3 nodes");
    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    let amount: u128 = 10000;
    let preimage = gen_rand_sha256_hash();
    let invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(amount))
        .payment_preimage(preimage)
        .payee_pub_key(node_c.get_public_key().into())
        .expiry_time(Duration::from_secs(3600))
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build invoice");
    let payment_hash = *invoice.payment_hash();
    // Without the preimage, C holds the TLC until it settles the invoice.
    node_c.insert_invoice(invoice.clone(), None);

    insert_local_invoice(&node_b, payment_hash, amount);
    let local_invoice_status = node_b.get_invoice_status(&payment_hash);
    let b_balance = || {
        channels
            .iter()
            .map(|channel_id| node_b.get_local_balance_from_channel(*channel_id))
            .sum::<u128>()
    };
    let b_balance_before = b_balance();

    node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            max_fee_amount: Some(5000),
            trampoline_hops: Some(vec![node_b.get_public_key()]),
            ..Default::default()
        })
        .await
        .expect("send payment");

    wait_until_timeout(20_000, || {
        node_c
            .store
            .get_node_hold_tlcs()
            .iter()
            .any(|(hash, _)| *hash == payment_hash)
    })
    .await;
    tokio::time::sleep(hold_at_payee_for).await;
    let upstream_tlc_pending = node_b
        .get_channel_actor_state(channels[0])
        .tlc_state
        .all_tlcs()
        .any(|tlc| {
            tlc.is_received() && tlc.payment_hash == payment_hash && tlc.removed_reason.is_none()
        });
    assert!(
        upstream_tlc_pending,
        "trampoline resolved the upstream TLC while its forwarded TLC is still held"
    );

    node_c
        .settle_invoice(&payment_hash, preimage)
        .await
        .expect("C settles its invoice");
    node_a.wait_until_payment_finished(payment_hash).await;
    // B's balances move once both removals are committed.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while b_balance() < b_balance_before && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        b_balance() >= b_balance_before,
        "trampoline paid downstream without being paid upstream: balance {} -> {}",
        b_balance_before,
        b_balance()
    );
    assert_eq!(
        node_b.get_invoice_status(&payment_hash),
        local_invoice_status,
        "forwarding must not touch the trampoline's own invoice"
    );
}

#[tokio::test]
async fn test_trampoline_forward_ignores_cancelled_local_invoice() {
    assert_trampoline_forward_ignores_local_invoice(
        Duration::from_secs(2),
        |node, payment_hash, amount| {
            insert_local_hold_invoice(node, payment_hash, amount, None, Duration::from_secs(3600));
            node.cancel_invoice(&payment_hash);
        },
    )
    .await;
}

#[tokio::test]
async fn test_trampoline_forward_ignores_local_invoice_of_other_udt() {
    assert_trampoline_forward_ignores_local_invoice(
        Duration::from_secs(2),
        |node, payment_hash, amount| {
            insert_local_hold_invoice(
                node,
                payment_hash,
                amount,
                Some(ckb_types::packed::Script::default()),
                Duration::from_secs(3600),
            );
        },
    )
    .await;
}

/// An open single-path invoice for more than the forwarded amount.
#[tokio::test]
async fn test_trampoline_forward_ignores_open_local_invoice_of_larger_amount() {
    assert_trampoline_forward_ignores_local_invoice(
        Duration::from_secs(2),
        |node, payment_hash, amount| {
            insert_local_hold_invoice(
                node,
                payment_hash,
                amount * 100,
                None,
                Duration::from_secs(3600),
            );
        },
    )
    .await;
}

/// The local hold invoice expires, and with it the hold, while C still holds the forwarded TLC.
#[tokio::test]
async fn test_trampoline_forward_ignores_open_local_hold_invoice() {
    assert_trampoline_forward_ignores_local_invoice(
        Duration::from_secs(10),
        |node, payment_hash, amount| {
            insert_local_hold_invoice(node, payment_hash, amount, None, Duration::from_secs(8));
        },
    )
    .await;
}

#[tokio::test]
async fn test_default_trampoline_nodes_routing_with_sync_disabled_on_sender() {
    init_tracing();

    // Light node A (sync_network_graph = false, default_trampoline_nodes = [hub B])
    // --(private)--> hub B --(private)--> seller C.
    // A has no downstream gossip graph for B -> C and should automatically fall back to B as
    // trampoline hop without requiring explicit `trampoline_hops`.
    let mut node_b = NetworkNode::new_with_node_name("node-hub").await;
    let mut node_c = NetworkNode::new_with_node_name("node-seller").await;
    let hub_pubkey = node_b.get_public_key();

    let node_a_config = NetworkNodeConfigBuilder::new()
        .node_name(Some("node-light".to_string()))
        .base_dir_prefix("test-default-trampoline-light-")
        .fiber_config_updater(move |config| {
            config.sync_network_graph = Some(false);
            config.default_trampoline_nodes = vec![hub_pubkey];
        })
        .build();
    let mut node_a = NetworkNode::new_with_config(node_a_config).await;

    node_a.connect_to(&mut node_b).await;
    node_b.connect_to(&mut node_c).await;

    establish_channel_between_nodes(
        &mut node_a,
        &mut node_b,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    establish_channel_between_nodes(
        &mut node_b,
        &mut node_c,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    wait_until_async_timeout(|| async { !node_a.get_network_graph_channels().await.is_empty() })
        .await;

    // 1-hop direct payment A -> B still uses direct routing with zero fee.
    let (direct_invoice, _direct_preimage) = node_b.gen_basic_invoice(10_000);
    let direct_res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(direct_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("1-hop direct payment should succeed");
    node_a.wait_until_success(direct_res.payment_hash).await;
    let direct_payment = node_a.get_payment_result(direct_res.payment_hash).await;
    assert_eq!(direct_payment.fee, 0);

    // 2-hop payment A -> B -> C without explicit `trampoline_hops` should succeed automatically.
    let (invoice, _preimage) = node_c.gen_basic_invoice(10_000);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("2-hop payment should auto-select configured default trampoline hub");
    node_a.wait_until_success(res.payment_hash).await;

    // 2-hop hold payment A -> B -> C without explicit `trampoline_hops` should also succeed.
    let hold_preimage = gen_rand_sha256_hash();
    let hold_invoice = InvoiceBuilder::new(Currency::Fibd)
        .amount(Some(10_000))
        .payment_preimage(hold_preimage)
        .payee_pub_key(node_c.get_public_key().into())
        .expiry_time(Duration::from_secs(3600))
        .build_with_sign(|hash| SECP256K1.sign_ecdsa_recoverable(hash, &node_c.private_key.0))
        .expect("build hold invoice");
    let hold_hash = *hold_invoice.payment_hash();
    node_c.insert_invoice(hold_invoice.clone(), None);

    node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(hold_invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect("2-hop hold payment should start");

    wait_until_timeout(20_000, || {
        node_c
            .store
            .get_node_hold_tlcs()
            .iter()
            .any(|(hash, _)| *hash == hold_hash)
    })
    .await;
    node_c
        .settle_invoice(&hold_hash, hold_preimage)
        .await
        .expect("seller settles hold invoice");
    node_a.wait_until_success(hold_hash).await;
}

#[tokio::test]
async fn test_default_trampoline_nodes_empty_fails_closed_with_no_path() {
    init_tracing();

    // Without configured `default_trampoline_nodes`, even a light node (`sync_network_graph = false`)
    // must fail closed rather than delegating to an unvetted peer.
    let nodes = NetworkNode::new_n_interconnected_nodes_with_config(3, |i| {
        let mut builder = NetworkNodeConfigBuilder::new()
            .node_name(Some(format!("node-{}", i)))
            .base_dir_prefix(&format!("test-default-trampoline-empty-{}-", i));
        if i == 0 {
            builder = builder.fiber_config_updater(|config| {
                config.sync_network_graph = Some(false);
            });
        }
        builder.build()
    })
    .await;

    let [mut node_a, mut node_b, mut node_c] = nodes.try_into().expect("3 nodes");

    establish_channel_between_nodes(
        &mut node_a,
        &mut node_b,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    establish_channel_between_nodes(
        &mut node_b,
        &mut node_c,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    wait_until_async_timeout(|| async { !node_a.get_network_graph_channels().await.is_empty() })
        .await;

    let (invoice, _preimage) = node_c.gen_basic_invoice(10_000);
    let err = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect_err("2-hop payment without default_trampoline_nodes must fail closed");
    assert!(
        err.to_string().contains("no path found"),
        "expected no path found, got: {err}"
    );
}

#[tokio::test]
async fn test_default_trampoline_nodes_with_sync_enabled_private_downstream_and_explicit_guard() {
    init_tracing();

    // Sender A keeps gossip sync enabled and explicitly configures `default_trampoline_nodes = [B]`.
    // Because B -> C is private, A has no local route to C and falls back to B as trampoline.
    // Meanwhile, explicit `trampoline_hops` must never be overridden or prepended with B.
    let mut node_b = NetworkNode::new_with_node_name("node-hub").await;
    let mut node_c = NetworkNode::new_with_node_name("node-seller").await;
    let hub_pubkey = node_b.get_public_key();

    let node_a_config = NetworkNodeConfigBuilder::new()
        .node_name(Some("node-sync".to_string()))
        .base_dir_prefix("test-default-trampoline-opt-in-")
        .fiber_config_updater(move |config| {
            config.sync_network_graph = Some(true);
            config.default_trampoline_nodes = vec![hub_pubkey];
        })
        .build();
    let mut node_a = NetworkNode::new_with_config(node_a_config).await;

    node_a.connect_to(&mut node_b).await;
    node_b.connect_to(&mut node_c).await;

    establish_channel_between_nodes(
        &mut node_a,
        &mut node_b,
        ChannelParameters {
            public: true,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    establish_channel_between_nodes(
        &mut node_b,
        &mut node_c,
        ChannelParameters {
            public: false,
            node_a_funding_amount: MIN_RESERVED_CKB + 1_000_000,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;

    wait_until_node_supports_trampoline_routing(&node_a, &node_b).await;

    // Explicit unreachable `trampoline_hops` must NOT have `hub_pubkey` prepended.
    let (explicit_invoice, _) = node_c.gen_basic_invoice(10_000);
    let unreachable_trampoline = gen_rand_fiber_public_key();
    let explicit_err = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(explicit_invoice.to_string()),
            max_fee_amount: Some(500),
            trampoline_hops: Some(vec![unreachable_trampoline]),
            dry_run: true,
            ..Default::default()
        })
        .await
        .expect_err("explicit unreachable trampoline_hops must not fall back to default hub");
    assert!(
        explicit_err.to_string().contains("no path found"),
        "expected no path found for explicit unreachable trampoline hop, got: {explicit_err}"
    );

    // Without explicit `trampoline_hops`, fallback selects configured hub B and succeeds.
    let (invoice, _preimage) = node_c.gen_basic_invoice(10_000);
    let res = node_a
        .send_payment(SendPaymentCommand {
            invoice: Some(invoice.to_string()),
            ..Default::default()
        })
        .await
        .expect(
            "configured default_trampoline_nodes should route across private downstream channel",
        );
    node_a.wait_until_success(res.payment_hash).await;
}
