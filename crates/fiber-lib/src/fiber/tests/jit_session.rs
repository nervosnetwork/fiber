use ckb_types::packed::Script;
use ckb_types::prelude::{Builder, Entity, Pack};
use fiber_types::{ChannelFlags, Hash256, Pubkey};
use musig2::SecNonce;

use crate::fiber::config::JitChannelConfig;
use crate::fiber::jit::{jit_channel_funding_amount, JitInboundOpen, JitSession};
use crate::fiber::types::{JitChannelRegister, OpenChannelV2};
use crate::{gen_rand_fiber_private_key, gen_rand_fiber_public_key};

fn register(open_fee: u128) -> JitChannelRegister {
    JitChannelRegister {
        funding_udt_type_script: None,
        max_amount: u128::MAX,
        open_fee,
    }
}

fn capped_session(peer: Pubkey) -> JitSession {
    JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(u128::MAX),
        max_open_fee: Some(u128::MAX),
        ..JitChannelConfig::default()
    })
}

#[test]
fn funding_keeps_spare_inbound_inside_the_cap() {
    assert_eq!(jit_channel_funding_amount(100, 99, 0, 1_000), Ok(199));
    assert_eq!(jit_channel_funding_amount(100, 99, 500, 1_000), Ok(699));
    assert_eq!(jit_channel_funding_amount(100, 99, 5_000, 1_000), Ok(1_000));
    assert_eq!(
        jit_channel_funding_amount(900, 200, 500, 1_000),
        Err("JIT funding amount exceeds maximum")
    );
    assert_eq!(
        jit_channel_funding_amount(u128::MAX, 1, 0, u128::MAX),
        Err("JIT funding amount overflows")
    );
}

#[test]
fn inbound_cushion_stays_inside_the_registered_maximum() {
    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig {
        inbound_cushion: 50,
        ..JitChannelConfig::default()
    });
    session.insert_registration(
        peer,
        JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 100,
            open_fee: 0,
        }
        .into(),
    );
    assert_eq!(session.inbound_cushion_within_registration(&peer, 100), 0);
    assert_eq!(session.inbound_cushion_within_registration(&peer, 80), 20);
    assert_eq!(session.inbound_cushion_within_registration(&peer, 40), 50);

    let reserved = 10;
    let cushion = session.inbound_cushion_within_registration(&peer, 80);
    let total = jit_channel_funding_amount(80, reserved, cushion, 1_000).unwrap();
    let inbound = total - reserved;
    assert!(inbound <= 100);
    assert_eq!(inbound, 100);

    let udt_peer = gen_rand_fiber_public_key();
    session.insert_registration(
        udt_peer,
        JitChannelRegister {
            funding_udt_type_script: Some(Script::default()),
            max_amount: 100,
            open_fee: 0,
        }
        .into(),
    );
    assert_eq!(
        session.inbound_cushion_within_registration(&udt_peer, 40),
        0
    );
}

#[test]
fn lsp_ack_keeps_the_first_open_fee() {
    let peer = gen_rand_fiber_public_key();
    let mut session = capped_session(peer);
    assert!(session.accept_lsp(peer, &register(100)));
    assert_eq!(session.lsp_open_fee(), Some(100));
    assert!(!session.accept_lsp(peer, &register(500)));
    assert_eq!(session.lsp_open_fee(), Some(100));
    assert!(session.accept_lsp(peer, &register(100)));
    session.clear_session(peer);
    assert!(session.lsp_open_fee().is_none());
    assert!(session.accept_lsp(peer, &register(500)));
    assert_eq!(session.lsp_open_fee(), Some(500));
}

#[test]
fn lsp_ack_rejects_an_open_fee_above_the_receiver_maximum() {
    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(u128::MAX),
        max_open_fee: Some(100),
        ..JitChannelConfig::default()
    });
    assert!(!session.accept_lsp(peer, &register(101)));
    assert!(session.lsp_open_fee().is_none());
    assert!(session.accept_lsp(peer, &register(100)));
    assert_eq!(session.lsp_open_fee(), Some(100));
}

fn inbound_open(amount: u128, flags: ChannelFlags, udt: bool) -> OpenChannelV2 {
    let nonce = SecNonce::build(gen_rand_fiber_private_key().as_ref())
        .build()
        .public_nonce();
    OpenChannelV2 {
        chain_hash: Hash256::default(),
        channel_id: Hash256::default(),
        funding_udt_type_script: udt.then(Script::default),
        funding_amount: amount,
        shutdown_script: Script::default(),
        reserved_ckb_amount: 0,
        funding_fee_rate: 0,
        commitment_fee_rate: 0,
        commitment_delay_epoch: 0,
        max_tlc_value_in_flight: 0,
        max_tlc_number_in_flight: 0,
        funding_pubkey: gen_rand_fiber_public_key(),
        tlc_basepoint: gen_rand_fiber_public_key(),
        first_per_commitment_point: gen_rand_fiber_public_key(),
        second_per_commitment_point: gen_rand_fiber_public_key(),
        channel_announcement_nonce: None,
        initial_commitment_nonce: nonce,
        channel_flags: flags,
        channel_features: 1,
    }
}

#[test]
fn classify_open_aborts_public_udt_and_uncapped_opens() {
    let peer = gen_rand_fiber_public_key();
    let mut session = capped_session(peer);
    assert!(session.accept_lsp(peer, &register(0)));
    let private = inbound_open(50, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &private, false),
        JitInboundOpen::Accept
    ));

    let public = inbound_open(50, ChannelFlags::PUBLIC, false);
    assert!(matches!(
        session.classify_open(peer, &public, false),
        JitInboundOpen::Abort(_)
    ));
    let udt = inbound_open(50, ChannelFlags::empty(), true);
    assert!(matches!(
        session.classify_open(peer, &udt, false),
        JitInboundOpen::Abort(_)
    ));
    let one_way = inbound_open(50, ChannelFlags::ONE_WAY, false);
    assert!(matches!(
        session.classify_open(peer, &one_way, false),
        JitInboundOpen::Abort(_)
    ));
    let external = inbound_open(50, ChannelFlags::EXTERNAL_FUNDING, false);
    assert!(matches!(
        session.classify_open(peer, &external, false),
        JitInboundOpen::Abort(_)
    ));
    let zero = inbound_open(0, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &zero, false),
        JitInboundOpen::Abort(_)
    ));

    let mut uncapped = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_open_fee: Some(0),
        ..JitChannelConfig::default()
    });
    assert!(!uncapped.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 0,
            open_fee: 0,
        }
    ));
    assert!(matches!(
        uncapped.classify_open(peer, &private, false),
        JitInboundOpen::Pass
    ));

    let mut zero_capped = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(0),
        max_open_fee: Some(0),
        ..JitChannelConfig::default()
    });
    assert!(!zero_capped.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 0,
            open_fee: 0,
        }
    ));
}

#[test]
fn udt_ack_requires_the_registered_script_and_zero_fee() {
    let peer = gen_rand_fiber_public_key();
    let script = Script::default();
    let config = JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(1_000),
        max_open_fee: Some(u128::MAX),
        udt_type_script: Some(script.clone()),
        ..JitChannelConfig::default()
    };
    let ack = JitChannelRegister {
        funding_udt_type_script: Some(script),
        max_amount: 1_000,
        open_fee: 0,
    };
    let mut session = JitSession::new(config.clone());
    assert!(session.accept_lsp(peer, &ack));
    assert_eq!(session.lsp_open_fee(), Some(0));

    let mut priced = ack.clone();
    priced.open_fee = 1;
    let mut session = JitSession::new(config.clone());
    assert!(!session.accept_lsp(peer, &priced));
    assert!(session.lsp_open_fee().is_none());

    let mut ckb = ack.clone();
    ckb.funding_udt_type_script = None;
    let mut session = JitSession::new(config);
    assert!(!session.accept_lsp(peer, &ckb));
    assert!(session.lsp_open_fee().is_none());
}

#[test]
fn classify_open_accepts_only_the_registered_udt() {
    let peer = gen_rand_fiber_public_key();
    let script = Script::default();
    let mut session = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(100),
        max_open_fee: Some(0),
        udt_type_script: Some(script.clone()),
        ..JitChannelConfig::default()
    });
    assert!(session.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: Some(script),
            max_amount: 100,
            open_fee: 0,
        }
    ));

    let matching = inbound_open(50, ChannelFlags::empty(), true);
    assert!(matches!(
        session.classify_open(peer, &matching, false),
        JitInboundOpen::Accept
    ));
    assert!(matches!(
        session.classify_open(peer, &inbound_open(50, ChannelFlags::empty(), false), false),
        JitInboundOpen::Abort(_)
    ));
    let mut other_script = inbound_open(50, ChannelFlags::empty(), true);
    other_script.funding_udt_type_script = Some(Script::new_builder().args([1u8].pack()).build());
    assert!(matches!(
        session.classify_open(peer, &other_script, false),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(peer, &inbound_open(50, ChannelFlags::PUBLIC, true), false),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(peer, &inbound_open(50, ChannelFlags::ONE_WAY, true), false),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(50, ChannelFlags::EXTERNAL_FUNDING, true),
            false
        ),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(peer, &inbound_open(101, ChannelFlags::empty(), true), false),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(peer, &inbound_open(0, ChannelFlags::empty(), true), false),
        JitInboundOpen::Abort(_)
    ));
}

#[test]
fn one_open_does_not_cover_a_later_payment() {
    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig::default());
    let first = Hash256::default();
    let second = Hash256::from([1u8; 32]);
    let channel_id = Hash256::from([2u8; 32]);

    session.record_open(peer, channel_id, first);
    session.enqueue(peer, second);
    assert!(session.is_waiting(first));
    assert!(session.is_waiting(second));
    assert_eq!(session.front_queued(&peer), Some(second));

    assert_eq!(session.take_funded_payment(&peer), Some(first));
    assert!(!session.has_open(&peer));
    assert!(!session.is_waiting(first));
    assert_eq!(session.front_queued(&peer), Some(second));

    session.record_open(peer, channel_id, first);
    session.enqueue(peer, second);
    let (detached_peer, abandon) = session.detach(first);
    assert_eq!(detached_peer, Some(peer));
    assert_eq!(abandon, vec![channel_id]);
    assert!(!session.has_open(&peer));
    assert_eq!(session.front_queued(&peer), Some(second));
    assert!(session.is_waiting(second));
}

#[test]
fn reserved_channel_stays_with_its_payment_across_snapshot() {
    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig::default());
    let first = Hash256::default();
    let second = Hash256::from([1u8; 32]);
    let channel_id = Hash256::from([2u8; 32]);

    session.record_open(peer, channel_id, first);
    session.enqueue(peer, second);
    let saved = session.snapshot();
    assert_eq!(saved.opens.len(), 1);
    assert_eq!(saved.queued.len(), 1);
    assert_eq!(saved.queued[0].payments, vec![second]);

    session.reserve_channel(peer, channel_id, first);
    assert!(session.allows_channel_for_payment(channel_id, first));
    assert!(!session.allows_channel_for_payment(channel_id, second));
    let queued = session.take_queued(&peer);
    assert_eq!(queued, vec![second]);
    assert!(session.has_open(&peer));

    let mut restored = JitSession::new(JitChannelConfig::default());
    let saved = session.snapshot();
    for open in saved.opens {
        restored.record_open(open.peer, open.channel_id, open.payment_hash);
    }
    for reservation in &saved.reserved {
        restored.reserve_channel(
            reservation.peer,
            reservation.channel_id,
            reservation.payment_hash,
        );
    }
    assert!(restored.has_open(&peer));
    assert!(restored.allows_channel_for_payment(channel_id, first));
    assert!(!restored.allows_channel_for_payment(channel_id, second));
}

#[test]
fn ready_reservation_keeps_a_different_in_flight_open() {
    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig::default());
    let reserved_payment = Hash256::from([1u8; 32]);
    let opening_payment = Hash256::from([2u8; 32]);
    let reserved_channel = Hash256::from([3u8; 32]);
    let opening_channel = Hash256::from([4u8; 32]);

    session.record_open(peer, opening_channel, opening_payment);
    session.restore_ready_channel(peer, reserved_channel, reserved_payment, false);

    assert_eq!(session.open_id(&peer), Some(opening_channel));
    assert_eq!(session.open_payment(&peer), Some(opening_payment));
    assert!(session.allows_channel_for_payment(reserved_channel, reserved_payment));
    assert!(!session.allows_channel_for_payment(reserved_channel, opening_payment));
    assert_eq!(
        session.take_restored_forward(reserved_channel),
        Some(reserved_payment)
    );
    assert!(session.take_restored_forward(reserved_channel).is_none());
}

#[test]
fn lone_ready_reservation_claims_the_open_slot() {
    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig::default());
    let payment = Hash256::from([1u8; 32]);
    let channel_id = Hash256::from([3u8; 32]);

    session.restore_ready_channel(peer, channel_id, payment, false);

    assert_eq!(session.open_id(&peer), Some(channel_id));
    assert_eq!(session.open_payment(&peer), Some(payment));
    assert!(session.allows_channel_for_payment(channel_id, payment));
    assert!(session.restored_forward_channels(&peer).is_empty());
}

#[test]
fn existing_channel_wait_is_listed_for_its_peer() {
    let peer = gen_rand_fiber_public_key();
    let other = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig::default());
    let payment_hash = Hash256::from([4u8; 32]);
    session.wait_for_existing_channel(payment_hash, peer);
    assert_eq!(session.waiting_existing_for_peer(&peer), vec![payment_hash]);
    assert!(session.waiting_existing_for_peer(&other).is_empty());
    session.forget_direct_retry(payment_hash);
    assert!(session.waiting_existing_for_peer(&peer).is_empty());
}

#[test]
fn sponsor_state_persists_reconciles_and_restores() {
    let peer1 = gen_rand_fiber_public_key();
    let peer2 = gen_rand_fiber_public_key();
    let channel1 = Hash256::from([11u8; 32]);
    let channel2 = Hash256::from([12u8; 32]);
    let payment1 = Hash256::from([21u8; 32]);
    let payment2 = Hash256::from([22u8; 32]);

    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        sponsor_receiver_reserve: true,
        sponsor_max_total_ckb: Some(25_000),
        ..JitChannelConfig::default()
    });
    session.record_open(peer1, channel1, payment1);
    session.reserve_sponsored_open(peer1, channel1, 12_000);
    // Reconcile actual remote reserve down to 10_000.
    assert!(session.reconcile_sponsored_open(channel1, Some(10_000)));
    assert_eq!(session.sponsored_channel_cap(&channel1), Some(10_000));
    assert!(!session.peer_eligible_for_sponsor(&peer2, 16_000, false));
    assert!(session.peer_eligible_for_sponsor(&peer2, 15_000, false));

    // Finalizing channel1 keeps its 10_000 in the cumulative budget while clearing the open entry.
    assert!(session.finalize_sponsored_open(&channel1));
    assert!(!session.has_sponsored_channel(&channel1));

    session.record_open(peer2, channel2, payment2);
    session.reserve_sponsored_open(peer2, channel2, 15_000);

    let saved = session.snapshot();
    assert_eq!(saved.sponsored_total_ckb, 25_000);
    assert_eq!(saved.sponsored_opens.len(), 1);
    assert_eq!(saved.sponsored_opens[0].channel_id, channel2);
    assert_eq!(saved.sponsored_opens[0].reserve_ckb, 15_000);

    let mut restored = JitSession::new(JitChannelConfig {
        service_enabled: true,
        sponsor_receiver_reserve: true,
        sponsor_max_total_ckb: Some(25_000),
        ..JitChannelConfig::default()
    });
    restored.restore_sponsored_state(
        saved.sponsored_total_ckb,
        saved
            .sponsored_opens
            .iter()
            .map(|o| (o.channel_id, o.peer, o.reserve_ckb))
            .collect(),
    );
    let peer3 = gen_rand_fiber_public_key();
    assert!(!restored.peer_eligible_for_sponsor(&peer3, 1, false));

    // Refunding an un-signed sponsored open restores its reserve back to the budget.
    assert!(restored.reconcile_sponsored_open(channel2, None));
    assert!(!restored.has_sponsored_channel(&channel2));
    assert!(restored.peer_eligible_for_sponsor(&peer3, 15_000, false));
    assert!(!restored.peer_eligible_for_sponsor(&peer3, 15_001, false));
}

#[test]
fn classify_open_aborts_unregistered_peer_forging_reserve_carve_out() {
    let other_lsp = gen_rand_fiber_public_key();
    let attacker = gen_rand_fiber_public_key();
    let forged = inbound_open(50, ChannelFlags::JIT_RESERVE_CARVE_OUT, false);

    let no_jit = JitSession::new(JitChannelConfig::default());
    assert!(matches!(
        no_jit.classify_open(attacker, &forged, false),
        JitInboundOpen::Abort(_)
    ));

    let with_other_lsp = capped_session(other_lsp);
    assert!(matches!(
        with_other_lsp.classify_open(attacker, &forged, false),
        JitInboundOpen::Abort(_)
    ));
}

#[test]
fn self_funded_funding_amount_deducts_reserve_and_open_fee() {
    let reserve = 10_000_000_000u128;
    let open_fee = 200_000_000u128;
    let max_funding = 100_000_000_000u128;

    assert!(crate::fiber::jit::jit_self_funded_channel_funding_amount(
        reserve + open_fee,
        reserve,
        reserve,
        open_fee,
        0,
        max_funding,
    )
    .is_err());

    let (funding_amount, tlc_amount) = crate::fiber::jit::jit_self_funded_channel_funding_amount(
        15_000_000_000,
        reserve,
        reserve,
        open_fee,
        0,
        max_funding,
    )
    .expect("valid carve-out");
    assert_eq!(tlc_amount, 4_800_000_000);
    assert_eq!(funding_amount, reserve + tlc_amount);
}
