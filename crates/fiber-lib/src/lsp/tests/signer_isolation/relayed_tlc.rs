//! A TLC relayed by an outside payer into a hosted tenant's private channel.

use std::time::Duration;

use crate::{
    fiber::{config, payment::SendPaymentCommand},
    fiber_types::{ChannelState, HopHint, PaymentStatus},
    tests::{
        establish_channel_between_nodes, wait_until_node_supports_trampoline_routing,
        ChannelParameters, NetworkNode, HUGE_CKB_AMOUNT,
    },
};

use super::{open_hosted_external_channel, TestLspFixture};

#[tokio::test]
async fn hosted_tenant_channel_refuses_a_relayed_tlc() {
    let mut fixture = TestLspFixture::new("relayed-tlc").await;
    let mut payer = NetworkNode::new_with_node_name("relayed-tlc-payer").await;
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
