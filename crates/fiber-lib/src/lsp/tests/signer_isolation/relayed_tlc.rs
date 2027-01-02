//! A TLC relayed by an outside payer into a hosted tenant's private channel.

use std::time::Duration;

use crate::{
    fiber::{config, payment::SendPaymentCommand},
    fiber_types::{ChannelState, Hash256, HopHint, PaymentStatus, TlcErrorCode},
    tests::{
        establish_channel_between_nodes, wait_until_node_supports_trampoline_routing,
        ChannelParameters, NetworkNode, HUGE_CKB_AMOUNT,
    },
};

use super::{open_hosted_external_channel, TestLspFixture};

async fn setup_hosted_relay(name: &str) -> (TestLspFixture, NetworkNode, Hash256) {
    let mut fixture = TestLspFixture::new(name).await;
    let mut payer = NetworkNode::new_with_node_name(&format!("{name}-payer")).await;
    payer.connect_to(&mut fixture.public_t).await;
    establish_channel_between_nodes(
        &mut fixture.public_t,
        &mut payer,
        ChannelParameters {
            public: true,
            node_a_funding_amount: HUGE_CKB_AMOUNT,
            node_b_funding_amount: HUGE_CKB_AMOUNT,
            ..Default::default()
        },
    )
    .await;
    wait_until_node_supports_trampoline_routing(&payer, &fixture.public_t).await;

    let (_, _, _, client) = fixture.register_tenant(1).await;
    let (channel_id, sdk) = open_hosted_external_channel(&fixture, &client).await;
    sdk.finish_opening(&fixture.public_t, channel_id).await;
    (fixture, payer, channel_id)
}

#[tokio::test]
async fn hosted_tenant_rejects_unregistered_trampoline_payment() {
    let (fixture, payer, channel_id) = setup_hosted_relay("hosted-trampoline").await;
    let public_t = &fixture.public_t;
    let before = public_t.get_channel_actor_state(channel_id);
    assert_eq!(before.state, ChannelState::ChannelReady);

    let payment_hash = payer
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(before.get_remote_pubkey()),
            amount: Some(1_000_000),
            keysend: Some(true),
            max_fee_amount: Some(100_000),
            trampoline_hops: Some(vec![public_t.pubkey]),
            ..Default::default()
        })
        .await
        .expect("start trampoline payment")
        .payment_hash;

    payer.wait_until_failed(payment_hash).await;
    assert_eq!(
        payer
            .get_payment_result(payment_hash)
            .await
            .failed_error_code,
        Some(TlcErrorCode::IncorrectOrUnknownPaymentDetails)
    );
    // The channel guard would also refuse a fallback forward. Admission must
    // reject it before Public T even starts an ordinary payment session.
    assert!(public_t.get_payment_session(payment_hash).is_none());
    let after = public_t.get_channel_actor_state(channel_id);
    assert_eq!(
        after.get_next_offering_tlc_id(),
        before.get_next_offering_tlc_id()
    );
}

#[tokio::test]
async fn hosted_tenant_channel_refuses_a_relayed_tlc() {
    let (fixture, payer, channel_id) = setup_hosted_relay("relayed-tlc").await;
    let state = fixture.public_t.get_channel_actor_state(channel_id);
    assert_eq!(state.state, ChannelState::ChannelReady);
    let hint = HopHint {
        pubkey: fixture.public_t.pubkey,
        channel_outpoint: state.must_get_funding_transaction_outpoint(),
        fee_rate: config::DEFAULT_TLC_FEE_PROPORTIONAL_MILLIONTHS as u64,
        tlc_expiry_delta: config::DEFAULT_TLC_EXPIRY_DELTA,
    };

    let payment_hash = payer
        .send_payment(SendPaymentCommand {
            target_pubkey: Some(state.get_remote_pubkey()),
            amount: Some(1_000_000),
            keysend: Some(true),
            hop_hints: Some(vec![hint]),
            ..Default::default()
        })
        .await
        .expect("the outside payer starts the payment")
        .payment_hash;

    let mut status = PaymentStatus::Inflight;
    for _ in 0..300 {
        status = payer.get_payment_status(payment_hash).await;
        if status == PaymentStatus::Failed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(status, PaymentStatus::Failed, "the relay is refused");
    let tlcs = fixture
        .public_t
        .get_channel_actor_state(channel_id)
        .tlc_state
        .all_tlcs()
        .count();
    assert_eq!(tlcs, 0, "no TLC entered the hosted tenant channel");
}
