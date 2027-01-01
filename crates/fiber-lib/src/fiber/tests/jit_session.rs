use std::collections::HashMap;

use ckb_types::packed::Script;
use ckb_types::prelude::{Builder, Entity, Pack};
use fiber_types::{ChannelFlags, Hash256, Pubkey};
use musig2::SecNonce;

use crate::fiber::config::{JitChannelConfig, JitUdtPolicy};
use crate::fiber::jit::{jit_channel_funding_amount, JitInboundOpen, JitSession};
use crate::fiber::types::{JitChannelRegister, OpenChannelV2};
use crate::{gen_rand_fiber_private_key, gen_rand_fiber_public_key};

fn register(open_fee: u128) -> JitChannelRegister {
    JitChannelRegister {
        funding_udt_type_script: None,
        max_amount: u128::MAX,
        open_fee,
        min_amount: 0,
        flags: 0,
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
            min_amount: 0,
            flags: 0,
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
            min_amount: 0,
            flags: 0,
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
    session.record_outbound_register(None, false, false);
    assert!(session.accept_lsp(peer, &register(100)));
    assert_eq!(session.lsp_open_fee(&None), Some(100));
    assert!(!session.accept_lsp(peer, &register(500)));
    assert_eq!(session.lsp_open_fee(&None), Some(100));
    assert!(session.accept_lsp(peer, &register(100)));
    session.clear_session(peer);
    assert!(session.lsp_open_fee(&None).is_none());
    session.record_outbound_register(None, false, false);
    assert!(session.accept_lsp(peer, &register(500)));
    assert_eq!(session.lsp_open_fee(&None), Some(500));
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
    session.record_outbound_register(None, false, false);
    assert!(!session.accept_lsp(peer, &register(101)));
    assert!(session.lsp_open_fee(&None).is_none());
    assert!(session.accept_lsp(peer, &register(100)));
    assert_eq!(session.lsp_open_fee(&None), Some(100));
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
        max_tlc_value_in_flight: 100,
        max_tlc_number_in_flight: 1,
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
    session.record_outbound_register(None, false, false);
    assert!(session.accept_lsp(peer, &register(0)));
    let private = inbound_open(50, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &private, false, 1, || true),
        JitInboundOpen::Accept
    ));

    let public = inbound_open(50, ChannelFlags::PUBLIC, false);
    assert!(matches!(
        session.classify_open(peer, &public, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));
    let udt = inbound_open(50, ChannelFlags::empty(), true);
    assert!(matches!(
        session.classify_open(peer, &udt, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));
    let one_way = inbound_open(50, ChannelFlags::ONE_WAY, false);
    assert!(matches!(
        session.classify_open(peer, &one_way, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));
    let external = inbound_open(50, ChannelFlags::EXTERNAL_FUNDING, false);
    assert!(matches!(
        session.classify_open(peer, &external, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));
    let zero = inbound_open(0, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &zero, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));

    let mut uncapped = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_open_fee: Some(0),
        ..JitChannelConfig::default()
    });
    uncapped.record_outbound_register(None, false, false);
    assert!(!uncapped.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 0,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
    ));
    assert!(matches!(
        uncapped.classify_open(peer, &private, false, 1, || true),
        JitInboundOpen::Pass
    ));

    let mut zero_capped = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(0),
        max_open_fee: Some(0),
        ..JitChannelConfig::default()
    });
    zero_capped.record_outbound_register(None, false, false);
    assert!(!zero_capped.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 0,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
    ));
}

#[test]
fn udt_ack_requires_the_registered_script_and_zero_fee() {
    let peer = gen_rand_fiber_public_key();
    let script = Script::default();
    let mut udts = HashMap::new();
    udts.insert(
        script.clone(),
        JitUdtPolicy {
            max_amount: Some(1_000),
            ..JitUdtPolicy::default()
        },
    );
    let config = JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: None,
        max_open_fee: Some(u128::MAX),
        udts,
        has_configured_udts: true,
        ..JitChannelConfig::default()
    };
    let ack = JitChannelRegister {
        funding_udt_type_script: Some(script.clone()),
        max_amount: 1_000,
        open_fee: 0,
        min_amount: 0,
        flags: 0,
    };
    let mut session = JitSession::new(config.clone());
    session.record_outbound_register(Some(script.clone()), false, false);
    assert!(session.accept_lsp(peer, &ack));
    assert_eq!(session.lsp_open_fee(&Some(script.clone())), Some(0));

    let mut priced = ack.clone();
    priced.open_fee = 1;
    let mut session = JitSession::new(config.clone());
    session.record_outbound_register(Some(script.clone()), false, false);
    assert!(!session.accept_lsp(peer, &priced));
    assert!(session.lsp_open_fee(&Some(script.clone())).is_none());

    let mut ckb = ack.clone();
    ckb.funding_udt_type_script = None;
    let mut session = JitSession::new(config);
    session.record_outbound_register(Some(script.clone()), false, false);
    assert!(!session.accept_lsp(peer, &ckb));
    assert!(session.lsp_open_fee(&Some(script)).is_none());
    assert!(session.lsp_open_fee(&None).is_none());
}

#[test]
fn classify_open_accepts_only_the_registered_udt() {
    let peer = gen_rand_fiber_public_key();
    let script = Script::default();
    let mut udts = HashMap::new();
    udts.insert(
        script.clone(),
        JitUdtPolicy {
            max_amount: Some(100),
            ..JitUdtPolicy::default()
        },
    );
    let mut session = JitSession::new(JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: None,
        max_open_fee: Some(0),
        udts,
        has_configured_udts: true,
        ..JitChannelConfig::default()
    });
    session.record_outbound_register(Some(script.clone()), false, false);
    assert!(session.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: Some(script),
            max_amount: 100,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
    ));

    let matching = inbound_open(50, ChannelFlags::empty(), true);
    assert!(matches!(
        session.classify_open(peer, &matching, false, 1, || true),
        JitInboundOpen::Accept
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(50, ChannelFlags::empty(), false),
            false,
            1,
            || true,
        ),
        JitInboundOpen::Abort(_)
    ));
    let mut other_script = inbound_open(50, ChannelFlags::empty(), true);
    other_script.funding_udt_type_script = Some(Script::new_builder().args([1u8].pack()).build());
    assert!(matches!(
        session.classify_open(peer, &other_script, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(50, ChannelFlags::PUBLIC, true),
            false,
            1,
            || true,
        ),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(50, ChannelFlags::ONE_WAY, true),
            false,
            1,
            || true,
        ),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(50, ChannelFlags::EXTERNAL_FUNDING, true),
            false,
            1,
            || true,
        ),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(101, ChannelFlags::empty(), true),
            false,
            1,
            || true,
        ),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(
            peer,
            &inbound_open(0, ChannelFlags::empty(), true),
            false,
            1,
            || true,
        ),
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
        no_jit.classify_open(attacker, &forged, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));

    let with_other_lsp = capped_session(other_lsp);
    assert!(matches!(
        with_other_lsp.classify_open(attacker, &forged, false, 1, || true),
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

#[test]
fn lsp_ack_rejects_flag_upgrades_and_mid_session_self_funded_flip() {
    use crate::fiber::types::{
        JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE, JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE,
    };

    let peer = gen_rand_fiber_public_key();
    let mut session = capped_session(peer);

    // Without outbound register recorded, ack must be rejected.
    let flagged_ack = JitChannelRegister {
        funding_udt_type_script: None,
        max_amount: u128::MAX,
        open_fee: 0,
        min_amount: 10,
        flags: JIT_REGISTER_FLAG_SELF_FUNDED_RESERVE | JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE,
    };
    assert!(!session.accept_lsp(peer, &flagged_ack));

    // Outbound register without flags must reject flagged ack.
    session.record_outbound_register(None, false, false);
    assert!(!session.accept_lsp(peer, &flagged_ack));

    // Outbound without self_funded_reserve must reject ack asserting self_funded_reserve.
    session.record_outbound_register(None, false, true);
    assert!(!session.accept_lsp(peer, &flagged_ack));

    // Outbound with both flags accepts matching ack, then rejects mid-session flip.
    session.record_outbound_register(None, true, true);
    assert!(session.accept_lsp(peer, &flagged_ack));
    assert!(session.lsp_self_funded_reserve(&None));

    let mut flipped = flagged_ack.clone();
    flipped.flags = JIT_REGISTER_FLAG_RECEIVER_PAYS_OPEN_FEE;
    assert!(!session.accept_lsp(peer, &flipped));
    assert!(session.lsp_self_funded_reserve(&None));
}

#[test]
fn classify_open_enforces_tlc_floors_and_active_invoice() {
    let peer = gen_rand_fiber_public_key();
    let mut session = capped_session(peer);
    session.record_outbound_register(None, false, false);
    assert!(session.accept_lsp(peer, &register(0)));

    let mut zero_tlc_num = inbound_open(50, ChannelFlags::empty(), false);
    zero_tlc_num.max_tlc_number_in_flight = 0;
    assert!(matches!(
        session.classify_open(peer, &zero_tlc_num, false, 10, || true),
        JitInboundOpen::Abort(_)
    ));

    let mut zero_tlc_val = inbound_open(50, ChannelFlags::empty(), false);
    zero_tlc_val.max_tlc_value_in_flight = 0;
    assert!(matches!(
        session.classify_open(peer, &zero_tlc_val, false, 10, || true),
        JitInboundOpen::Abort(_)
    ));

    let below_floor = inbound_open(9, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &below_floor, false, 10, || true),
        JitInboundOpen::Abort(_)
    ));

    let valid = inbound_open(50, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &valid, false, 10, || false),
        JitInboundOpen::Abort(_)
    ));
    assert!(matches!(
        session.classify_open(peer, &valid, false, 10, || true),
        JitInboundOpen::Accept
    ));
}

#[test]
fn enqueue_caps_and_ip_bucket_pre_broadcast_accounting() {
    use crate::fiber::jit::{IpBucket, MAX_JIT_QUEUED_PER_PEER, MAX_JIT_QUEUED_TOTAL};
    use std::net::{IpAddr, Ipv6Addr};

    let config = JitChannelConfig {
        open_failure_cooldown_seconds: 30,
        ..JitChannelConfig::default()
    };
    let mut session = JitSession::new(config);

    // Per-peer queue cap.
    let peer = gen_rand_fiber_public_key();
    for i in 0..MAX_JIT_QUEUED_PER_PEER {
        let mut h = [0u8; 32];
        h[..8].copy_from_slice(&(i as u64).to_le_bytes());
        assert!(session.enqueue(peer, Hash256::from(h)));
    }
    assert!(!session.enqueue(peer, Hash256::from([0xffu8; 32])));

    // Global queue cap.
    let mut inserted = MAX_JIT_QUEUED_PER_PEER;
    let mut p_idx = 0usize;
    while inserted < MAX_JIT_QUEUED_TOTAL {
        let p = gen_rand_fiber_public_key();
        for j in 0..MAX_JIT_QUEUED_PER_PEER {
            if inserted >= MAX_JIT_QUEUED_TOTAL {
                break;
            }
            let mut h = [0u8; 32];
            h[0] = (p_idx & 0xff) as u8;
            h[1] = (j & 0xff) as u8;
            h[2] = 0x55;
            assert!(session.enqueue(p, Hash256::from(h)));
            inserted += 1;
        }
        p_idx += 1;
    }
    assert!(!session.enqueue(gen_rand_fiber_public_key(), Hash256::from([0xeeu8; 32])));

    // IPv6 /48 bucketing and Unknown (Tor) cap.
    let v6_a = IpBucket::from_opt(Some(IpAddr::V6(
        "2001:db8:abcd:0001::1".parse::<Ipv6Addr>().unwrap(),
    )));
    let v6_b = IpBucket::from_opt(Some(IpAddr::V6(
        "2001:db8:abcd:0002::99".parse::<Ipv6Addr>().unwrap(),
    )));
    assert_eq!(v6_a, v6_b);
    let unknown = IpBucket::from_opt(None);
    assert_eq!(session.effective_ip_open_limit(unknown), 2);
    assert_eq!(
        session.effective_ip_open_limit(v6_a),
        crate::fiber::config::DEFAULT_JIT_MAX_INFLIGHT_OPENS_PER_IP
    );

    // Pre-broadcast channel keeps slot & IP accounting after take_funded_payment.
    let pb_peer = gen_rand_fiber_public_key();
    let pb_ch = Hash256::from([0x11u8; 32]);
    let pb_pay = Hash256::from([0x22u8; 32]);
    session.record_open_with_bucket(pb_peer, pb_ch, pb_pay, v6_a);
    assert!(!session.allows_channel_for_payment(pb_ch, Hash256::from([0x33u8; 32])));
    session.record_pre_broadcast(pb_ch, pb_peer, pb_pay, 1000, v6_a);
    assert_eq!(session.opens_in_flight_count(), 1);
    assert_eq!(session.inflight_opens_for_ip(v6_b), 1);
    let _ = session.take_funded_payment(&pb_peer);
    assert_eq!(session.opens_in_flight_count(), 1);
    assert_eq!(session.inflight_opens_for_ip(v6_b), 1);
    session.remove_pre_broadcast(&pb_ch);
    assert_eq!(session.opens_in_flight_count(), 0);
    assert_eq!(session.inflight_opens_for_ip(v6_b), 0);

    // Cooldown aggregates across IPv6 /48, not across Unknown.
    session.record_open_failure_for_bucket(pb_peer, v6_a, 1_000);
    let other_v6_peer = gen_rand_fiber_public_key();
    assert!(session.is_in_open_cooldown_for_bucket(&other_v6_peer, v6_b, 2_000));
    session.record_open_failure_for_bucket(pb_peer, unknown, 1_000);
    assert!(!session.is_in_open_cooldown_for_bucket(&other_v6_peer, unknown, 2_000));

    // Cooldown backoff resets after staying expired for 2x base_seconds (60s).
    let decay_peer = gen_rand_fiber_public_key();
    let decay_ip = IpBucket::from_opt(Some(IpAddr::V4("198.51.100.7".parse().unwrap())));
    session.record_open_failure_for_bucket(decay_peer, decay_ip, 1_000); // until 31_000
    session.record_open_failure_for_bucket(decay_peer, decay_ip, 2_000); // backoff 60s -> until 62_000
    assert!(session.is_in_open_cooldown_for_bucket(&decay_peer, decay_ip, 61_999));
    // After 62_000 + 60_000 = 122_000, failure count resets to 1 (30s cooldown, not 120s).
    session.record_open_failure_for_bucket(decay_peer, decay_ip, 123_000);
    assert!(session.is_in_open_cooldown_for_bucket(&decay_peer, decay_ip, 152_999));
    assert!(!session.is_in_open_cooldown_for_bucket(&decay_peer, decay_ip, 153_001));

    // take_failed_open preserves the recorded IpBucket.
    let fail_peer = gen_rand_fiber_public_key();
    let fail_ch = Hash256::from([0x44u8; 32]);
    let fail_pay = Hash256::from([0x55u8; 32]);
    session.record_open_with_bucket(fail_peer, fail_ch, fail_pay, v6_a);
    assert_eq!(
        session.take_failed_open(fail_ch),
        Some((fail_peer, v6_a, fail_pay))
    );
}

#[test]
fn lsp_ack_rejects_mid_session_min_amount_mutation() {
    let peer = gen_rand_fiber_public_key();
    let mut session = capped_session(peer);
    session.record_outbound_register(None, false, false);
    let mut ack = register(0);
    ack.min_amount = 500;
    assert!(session.accept_lsp(peer, &ack));
    assert_eq!(session.lsp_min_amount(&None), Some(500));

    let mut mutated = ack.clone();
    mutated.min_amount = 999;
    assert!(!session.accept_lsp(peer, &mutated));
    assert_eq!(session.lsp_min_amount(&None), Some(500));

    mutated.min_amount = 0;
    assert!(!session.accept_lsp(peer, &mutated));
    assert_eq!(session.lsp_min_amount(&None), Some(500));
}

#[test]
fn multi_asset_session_tracks_ckb_and_multiple_udts_independently() {
    let peer = gen_rand_fiber_public_key();
    let udt_a = Script::new_builder().args([9u8; 32].as_slice()).build();
    let udt_b = Script::new_builder().args([8u8; 32].as_slice()).build();
    let udt_c = Script::new_builder().args([7u8; 32].as_slice()).build();

    let mut udts = HashMap::new();
    udts.insert(
        udt_a.clone(),
        JitUdtPolicy {
            min_amount: 10,
            max_funding: 5_000,
            ckb_capacity: 1_000,
            max_amount: Some(1_000),
        },
    );
    udts.insert(
        udt_b.clone(),
        JitUdtPolicy {
            min_amount: 20,
            max_funding: 8_000,
            ckb_capacity: 1_000,
            max_amount: Some(2_000),
        },
    );
    let config = JitChannelConfig {
        lsp_pubkey: Some(peer),
        max_amount: Some(10_000),
        max_open_fee: Some(500),
        udts,
        has_configured_udts: true,
        ..JitChannelConfig::default()
    };

    let mut session = JitSession::new(config);
    session.record_outbound_register(None, false, false);
    session.record_outbound_register(Some(udt_a.clone()), false, false);
    session.record_outbound_register(Some(udt_b.clone()), false, false);

    assert!(session.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 10_000,
            open_fee: 250,
            min_amount: 100,
            flags: 0,
        }
    ));
    assert!(session.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: Some(udt_a.clone()),
            max_amount: 1_000,
            open_fee: 0,
            min_amount: 10,
            flags: 0,
        }
    ));
    assert!(session.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: Some(udt_b.clone()),
            max_amount: 2_000,
            open_fee: 0,
            min_amount: 20,
            flags: 0,
        }
    ));

    assert_eq!(session.lsp_open_fee(&None), Some(250));
    assert_eq!(session.lsp_min_amount(&None), Some(100));
    assert_eq!(session.lsp_open_fee(&Some(udt_a.clone())), Some(0));
    assert_eq!(session.lsp_min_amount(&Some(udt_a.clone())), Some(10));
    assert_eq!(session.lsp_open_fee(&Some(udt_b.clone())), Some(0));
    assert_eq!(session.lsp_min_amount(&Some(udt_b.clone())), Some(20));

    // Mutating UDT A mid-session fails without disturbing CKB or UDT B.
    assert!(!session.accept_lsp(
        peer,
        &JitChannelRegister {
            funding_udt_type_script: Some(udt_a.clone()),
            max_amount: 1_000,
            open_fee: 0,
            min_amount: 99,
            flags: 0,
        }
    ));
    assert_eq!(session.lsp_min_amount(&Some(udt_a.clone())), Some(10));
    assert_eq!(session.lsp_min_amount(&Some(udt_b.clone())), Some(20));
    assert_eq!(session.lsp_open_fee(&None), Some(250));

    // classify_open accepts registered assets within their own max_amount and aborts unconfigured UDT C.
    let ckb_open = inbound_open(5_000, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(peer, &ckb_open, false, 1, || true),
        JitInboundOpen::Accept
    ));
    let mut udt_a_open = inbound_open(1_000, ChannelFlags::empty(), true);
    udt_a_open.funding_udt_type_script = Some(udt_a.clone());
    assert!(matches!(
        session.classify_open(peer, &udt_a_open, false, 1, || true),
        JitInboundOpen::Accept
    ));
    let mut udt_a_too_big = udt_a_open.clone();
    udt_a_too_big.funding_amount = 1_001;
    assert!(matches!(
        session.classify_open(peer, &udt_a_too_big, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));
    let mut udt_b_open = inbound_open(1_500, ChannelFlags::empty(), true);
    udt_b_open.funding_udt_type_script = Some(udt_b.clone());
    assert!(matches!(
        session.classify_open(peer, &udt_b_open, false, 1, || true),
        JitInboundOpen::Accept
    ));
    let mut udt_c_open = inbound_open(100, ChannelFlags::empty(), true);
    udt_c_open.funding_udt_type_script = Some(udt_c.clone());
    assert!(matches!(
        session.classify_open(peer, &udt_c_open, false, 1, || true),
        JitInboundOpen::Abort(_)
    ));

    // Pre-Init pending_registers preserves CKB + UDT A + UDT B without overwriting, and enforces asset cap.
    assert!(session.queue_register(
        peer,
        JitChannelRegister {
            funding_udt_type_script: None,
            max_amount: 10_000,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
        .into()
    ));
    assert!(session.queue_register(
        peer,
        JitChannelRegister {
            funding_udt_type_script: Some(udt_a.clone()),
            max_amount: 1_000,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
        .into()
    ));
    assert!(session.queue_register(
        peer,
        JitChannelRegister {
            funding_udt_type_script: Some(udt_b.clone()),
            max_amount: 2_000,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
        .into()
    ));
    assert!(!session.queue_register(
        peer,
        JitChannelRegister {
            funding_udt_type_script: Some(udt_c),
            max_amount: 100,
            open_fee: 0,
            min_amount: 0,
            flags: 0,
        }
        .into()
    ));
    let pending = session.take_pending_registers(&peer);
    assert_eq!(pending.len(), 3);
    assert!(pending[0].funding_udt_type_script.is_none());
    assert_eq!(
        pending
            .iter()
            .filter(|r| r.funding_udt_type_script == Some(udt_a.clone()))
            .count(),
        1
    );
    assert_eq!(
        pending
            .iter()
            .filter(|r| r.funding_udt_type_script == Some(udt_b.clone()))
            .count(),
        1
    );

    // clear_session removes all asset terms.
    session.clear_session(peer);
    assert!(session.lsp_open_fee(&None).is_none());
    assert!(session.lsp_open_fee(&Some(udt_a)).is_none());
    assert!(session.lsp_open_fee(&Some(udt_b)).is_none());
}

#[test]
fn classify_open_skips_invoice_lookup_for_ineligible_opens() {
    let lsp = gen_rand_fiber_public_key();
    let other_peer = gen_rand_fiber_public_key();
    let mut session = capped_session(lsp);
    session.record_outbound_register(None, false, false);
    assert!(session.accept_lsp(lsp, &register(0)));

    let valid = inbound_open(50, ChannelFlags::empty(), false);
    let panic_lookup = || -> bool {
        panic!("active JIT invoice lookup must not run for ineligible OpenChannelV2");
    };

    // Unregistered peer.
    assert!(matches!(
        session.classify_open(other_peer, &valid, false, 1, panic_lookup),
        JitInboundOpen::Pass
    ));
    // Unregistered asset (UDT).
    let udt = inbound_open(50, ChannelFlags::empty(), true);
    assert!(matches!(
        session.classify_open(lsp, &udt, false, 1, panic_lookup),
        JitInboundOpen::Abort(_)
    ));
    // Disallowed flags.
    let public = inbound_open(50, ChannelFlags::PUBLIC, false);
    assert!(matches!(
        session.classify_open(lsp, &public, false, 1, panic_lookup),
        JitInboundOpen::Abort(_)
    ));
    // Concurrent open in progress.
    assert!(matches!(
        session.classify_open(lsp, &valid, true, 1, panic_lookup),
        JitInboundOpen::Abort(_)
    ));
    // Amount below minimum floor.
    let small = inbound_open(5, ChannelFlags::empty(), false);
    assert!(matches!(
        session.classify_open(lsp, &small, false, 10, panic_lookup),
        JitInboundOpen::Abort(_)
    ));
}

#[test]
fn test_jit_dual_role_lsp_receiver_allows_new_invoice_for_lsp_only_udt() {
    let lsp = gen_rand_fiber_public_key();
    let udt_lsp_only = Script::new_builder().args([1u8].pack()).build();
    let udt_recv_enabled = Script::new_builder().args([2u8].pack()).build();
    let udt_recv_disabled = Script::new_builder().args([3u8].pack()).build();

    let mut udts = HashMap::new();
    udts.insert(
        udt_lsp_only.clone(),
        JitUdtPolicy {
            ckb_capacity: 20_000_000_000,
            max_funding: 1_000_000,
            min_amount: 100,
            max_amount: None,
        },
    );
    udts.insert(
        udt_recv_enabled.clone(),
        JitUdtPolicy {
            ckb_capacity: 20_000_000_000,
            max_funding: 1_000_000,
            min_amount: 100,
            max_amount: Some(50_000),
        },
    );
    udts.insert(
        udt_recv_disabled.clone(),
        JitUdtPolicy {
            ckb_capacity: 20_000_000_000,
            max_funding: 1_000_000,
            min_amount: 100,
            max_amount: Some(0),
        },
    );

    let dual_role = JitChannelConfig {
        service_enabled: true,
        lsp_pubkey: Some(lsp),
        max_amount: None,
        udts: udts.clone(),
        ..JitChannelConfig::default()
    };
    assert!(!dual_role.receiver_expects_jit_for_asset(&Some(udt_lsp_only.clone())));
    assert!(dual_role.receiver_expects_jit_for_asset(&Some(udt_recv_enabled.clone())));
    assert!(!dual_role.receiver_expects_jit_for_asset(&Some(udt_recv_disabled.clone())));
    assert!(!dual_role.receiver_expects_jit_for_asset(&None));

    // Receiver-only node: explicit Some(0) disables JIT; unset max_amount stays fail-closed.
    let receiver_only = JitChannelConfig {
        service_enabled: false,
        lsp_pubkey: Some(lsp),
        max_amount: None,
        udts,
        ..JitChannelConfig::default()
    };
    assert!(receiver_only.receiver_expects_jit_for_asset(&Some(udt_lsp_only)));
    assert!(receiver_only.receiver_expects_jit_for_asset(&Some(udt_recv_enabled)));
    assert!(!receiver_only.receiver_expects_jit_for_asset(&Some(udt_recv_disabled)));
    assert!(!receiver_only.receiver_expects_jit_for_asset(&None));
}

#[test]
fn persisted_registration_survives_clear_session_and_expires_by_ttl() {
    use crate::fiber::jit::{IpBucket, MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP};

    let peer = gen_rand_fiber_public_key();
    let bucket_a = IpBucket::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        open_fee: Some(1_000),
        offline_hold_seconds: 60,
        registration_ttl_seconds: 10,
        ..JitChannelConfig::default()
    });
    let reg = jit_registration_for_test(50_000, 1_000, 500, false, false);
    session.insert_registration(peer, reg.clone());
    let (persisted, evicted) =
        session.upsert_persisted_registration(peer, reg, bucket_a, false, 1_000);
    let persisted = persisted.expect("persisted record");
    assert!(evicted.is_empty());
    assert_eq!(persisted.registered_at_ms, 1_000);
    assert_eq!(persisted.expires_at_ms, 11_000);

    // clear_session clears live registration only, never persisted registration.
    assert!(session.clear_session(peer));
    assert!(!session.has_registration(&peer));
    assert!(session.serves_persisted_asset(&peer, &None, 5_000));
    assert!(session
        .effective_registration(&peer, &None, 5_000)
        .is_some());
    // At or after expires_at_ms, it is treated as expired.
    assert!(!session.serves_persisted_asset(&peer, &None, 11_000));
    assert!(session
        .effective_registration(&peer, &None, 11_000)
        .is_none());

    // Non-expired per-IP eviction at now_ms = 5_000: fills bucket_a to MAX (32), protecting
    // peers with channel history and active offline holds, and evicting the oldest unprotected peer.
    let history_peer = gen_rand_fiber_public_key();
    let (_, ev) = session.upsert_persisted_registration(
        history_peer,
        jit_registration_for_test(10_000, 0, 1, false, false),
        bucket_a,
        true,
        1_100,
    );
    assert!(ev.is_empty());
    for i in 0..(MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP - 2) {
        let p = gen_rand_fiber_public_key();
        let (_, ev) = session.upsert_persisted_registration(
            p,
            jit_registration_for_test(10_000, 0, 1, false, false),
            bucket_a,
            false,
            2_000 + i as u64,
        );
        assert!(ev.is_empty());
    }
    let extra = gen_rand_fiber_public_key();
    let (_, evicted) = session.upsert_persisted_registration(
        extra,
        jit_registration_for_test(10_000, 0, 1, false, false),
        bucket_a,
        false,
        5_000,
    );
    assert_eq!(
        evicted,
        vec![peer],
        "non-expired eviction must evict oldest unprotected peer (not channel-history peer)"
    );
    assert!(!session.serves_persisted_asset(&peer, &None, 5_000));
    assert!(session.serves_persisted_asset(&history_peer, &None, 5_000));
    assert!(session.serves_persisted_asset(&extra, &None, 5_000));
}

#[test]
fn persisted_registration_single_ip_churn_cannot_evict_other_ip() {
    use crate::fiber::jit::{IpBucket, MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP};

    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        open_fee: Some(1_000),
        offline_hold_seconds: 60,
        registration_ttl_seconds: 600,
        ..JitChannelConfig::default()
    });
    let victim = gen_rand_fiber_public_key();
    let victim_ip = IpBucket::V4(std::net::Ipv4Addr::new(1, 1, 1, 1));
    let attacker_ip = IpBucket::V4(std::net::Ipv4Addr::new(2, 2, 2, 2));
    let reg = jit_registration_for_test(50_000, 1_000, 500, false, false);
    assert!(session
        .upsert_persisted_registration(victim, reg.clone(), victim_ip, false, 1_000)
        .0
        .is_some());

    // Churn well past the per-IP cap from a single attacker IP with clear_session.
    for i in 0..(MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP * 2 + 10) {
        let p = gen_rand_fiber_public_key();
        let (_, evicted) = session.upsert_persisted_registration(
            p,
            reg.clone(),
            attacker_ip,
            false,
            2_000 + i as u64,
        );
        assert!(
            !evicted.contains(&victim),
            "attacker IP churn must never evict victim from another IP"
        );
        session.clear_session(p);
    }
    assert!(session.serves_persisted_asset(&victim, &None, 10_000));
}

#[test]
fn persisted_registration_two_ip_migration_cannot_bypass_per_ip_cap() {
    use crate::fiber::jit::{IpBucket, MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP};

    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        open_fee: Some(1_000),
        offline_hold_seconds: 60,
        registration_ttl_seconds: 600,
        ..JitChannelConfig::default()
    });
    let ip_a = IpBucket::V4(std::net::Ipv4Addr::new(10, 0, 0, 1));
    let ip_b = IpBucket::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));
    let reg = jit_registration_for_test(50_000, 1_000, 500, false, false);

    // Fill ip_b to its per-IP cap.
    let mut ip_b_peers = Vec::new();
    for i in 0..MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP {
        let p = gen_rand_fiber_public_key();
        assert!(session
            .upsert_persisted_registration(p, reg.clone(), ip_b, false, 1_000 + i as u64)
            .0
            .is_some());
        ip_b_peers.push(p);
    }

    // Register a peer from ip_a, then migrate it into ip_b: ip_b must evict its own oldest peer
    // instead of exceeding MAX_PERSISTED_JIT_REGISTRATIONS_PER_IP.
    let migrator = gen_rand_fiber_public_key();
    assert!(session
        .upsert_persisted_registration(migrator, reg.clone(), ip_a, false, 2_000)
        .0
        .is_some());
    let (_, evicted) = session.upsert_persisted_registration(migrator, reg, ip_b, false, 2_001);
    assert_eq!(
        evicted,
        vec![ip_b_peers[0]],
        "migrating an existing peer into a full IP bucket must enforce destination per-IP cap"
    );
    assert!(session.serves_persisted_asset(&migrator, &None, 3_000));
    assert!(!session.serves_persisted_asset(&ip_b_peers[0], &None, 3_000));
}

#[test]
fn persisted_registration_restored_bucket_isolated_from_unknown_ip_cap() {
    use crate::fiber::jit::{IpBucket, MAX_PERSISTED_JIT_REGISTRATIONS_UNKNOWN_IP};
    use fiber_types::{PersistedJitAssetRegistration, PersistedJitPeerRegistrations};

    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        open_fee: Some(1_000),
        offline_hold_seconds: 60,
        registration_ttl_seconds: 600,
        ..JitChannelConfig::default()
    });
    // Restore more peers than MAX_PERSISTED_JIT_REGISTRATIONS_UNKNOWN_IP.
    let mut restored_peers = Vec::new();
    for i in 0..(MAX_PERSISTED_JIT_REGISTRATIONS_UNKNOWN_IP + 4) {
        let peer = gen_rand_fiber_public_key();
        let record = PersistedJitPeerRegistrations {
            peer,
            assets: vec![PersistedJitAssetRegistration {
                funding_udt_type_script: None,
                max_amount: 50_000,
                open_fee: 1_000,
                min_amount: 500,
                self_funded_reserve: false,
                receiver_pays_open_fee: false,
                expires_at_ms: 100_000 + i as u64,
            }],
            registered_at_ms: 1_000,
            expires_at_ms: 100_000 + i as u64,
        };
        assert!(session.restore_persisted_registration(record, false, 2_000));
        restored_peers.push(peer);
    }

    // Churn Unknown-IP peers well past the Unknown cap; none of the restored peers may be evicted.
    let reg = jit_registration_for_test(50_000, 1_000, 500, false, false);
    for i in 0..(MAX_PERSISTED_JIT_REGISTRATIONS_UNKNOWN_IP * 2 + 2) {
        let p = gen_rand_fiber_public_key();
        let (_, evicted) = session.upsert_persisted_registration(
            p,
            reg.clone(),
            IpBucket::Unknown,
            false,
            2_000 + i as u64,
        );
        for rp in &restored_peers {
            assert!(
                !evicted.contains(rp),
                "Unknown-IP churn must never evict restored peer"
            );
        }
    }
    for rp in &restored_peers {
        assert!(session.serves_persisted_asset(rp, &None, 5_000));
    }
}

#[test]
fn persisted_registration_per_asset_ttl_expires_dropped_asset() {
    use crate::fiber::jit::IpBucket;

    let peer = gen_rand_fiber_public_key();
    let ip = IpBucket::V4(std::net::Ipv4Addr::new(3, 3, 3, 3));
    let udt_script = Script::new_builder().args([42u8].pack()).build();
    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        open_fee: Some(1_000),
        offline_hold_seconds: 60,
        registration_ttl_seconds: 10,
        ..JitChannelConfig::default()
    });
    let ckb_reg = jit_registration_for_test(50_000, 1_000, 500, false, false);
    let mut udt_reg = jit_registration_for_test(50_000, 0, 1, false, false);
    udt_reg.funding_udt_type_script = Some(udt_script.clone());

    assert!(session
        .upsert_persisted_registration(peer, ckb_reg.clone(), ip, false, 1_000)
        .0
        .is_some());
    assert!(session
        .upsert_persisted_registration(peer, udt_reg, ip, false, 1_000)
        .0
        .is_some());
    // Re-register CKB only at t = 9_000 (UDT expires at 11_000, CKB at 19_000).
    let (record, _) = session.upsert_persisted_registration(peer, ckb_reg, ip, false, 9_000);
    let record = record.expect("updated record");
    assert_eq!(record.assets.len(), 2);
    assert!(session.serves_persisted_asset(&peer, &None, 11_000));
    assert!(
        !session.serves_persisted_asset(&peer, &Some(udt_script.clone()), 11_000),
        "un-refreshed UDT asset must expire independently of CKB refresh"
    );

    // Cold restore prunes expired UDT asset while keeping active CKB asset.
    let mut restored = JitSession::new(JitChannelConfig {
        service_enabled: true,
        open_fee: Some(1_000),
        offline_hold_seconds: 60,
        registration_ttl_seconds: 10,
        ..JitChannelConfig::default()
    });
    assert!(restored.restore_persisted_registration(record, false, 11_000));
    assert!(restored.serves_persisted_asset(&peer, &None, 11_000));
    assert!(!restored.serves_persisted_asset(&peer, &Some(udt_script), 11_000));
}

#[test]
fn offline_hold_is_idempotent_bounded_and_survives_take_peer() {
    use crate::fiber::jit::{
        MAX_JIT_OFFLINE_HOLDS_PER_PEER, MAX_JIT_OFFLINE_HOLDS_PER_UPSTREAM,
        MAX_JIT_OFFLINE_HOLDS_TOTAL,
    };
    use fiber_types::PersistedJitOfflineHold;

    let peer = gen_rand_fiber_public_key();
    let mut session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        offline_hold_seconds: 60,
        registration_ttl_seconds: 60,
        ..JitChannelConfig::default()
    });
    let hash1 = Hash256::from([1u8; 32]);
    let upstream1 = gen_rand_fiber_public_key();
    let hold1 = PersistedJitOfflineHold {
        payment_hash: hash1,
        peer,
        deadline_ms: 50_000,
        held_at_ms: 10_000,
        needs_jit_open: true,
    };
    assert_eq!(
        session.hold_offline_payment(hold1.clone(), vec![upstream1]),
        Ok(true)
    );
    // Re-holding the same payment_hash is idempotent and keeps the original deadline.
    assert_eq!(
        session.hold_offline_payment(
            PersistedJitOfflineHold {
                deadline_ms: 99_999,
                ..hold1
            },
            vec![upstream1]
        ),
        Ok(false)
    );
    assert_eq!(
        session.offline_hold(&hash1).map(|h| h.deadline_ms),
        Some(50_000)
    );
    assert!(session.tracks_payment(hash1));
    assert!(!session.tracks_open_or_reservation(hash1));
    assert!(session.is_parked_offline(hash1));
    session.mark_offline_hold_waking(hash1);
    assert!(session.is_held_offline(hash1));
    assert!(!session.is_parked_offline(hash1));
    assert!(session.is_offline_hold_waking(&hash1));
    session.clear_offline_hold_waking_for_peer(&peer);
    assert!(session.is_parked_offline(hash1));

    // take_peer and clear_session must not drop offline holds.
    session.clear_session(peer);
    let (_, taken) = session.take_peer(&peer);
    assert!(taken.is_empty());
    assert!(session.is_held_offline(hash1));

    // Per-peer cap is enforced.
    for i in 1..MAX_JIT_OFFLINE_HOLDS_PER_PEER {
        let mut bytes = [0u8; 32];
        bytes[0] = (i + 1) as u8;
        assert_eq!(
            session.hold_offline_payment(
                PersistedJitOfflineHold {
                    payment_hash: Hash256::from(bytes),
                    peer,
                    deadline_ms: 50_000,
                    held_at_ms: 10_000 + i as u64,
                    needs_jit_open: true,
                },
                vec![]
            ),
            Ok(true)
        );
    }
    assert!(session
        .hold_offline_payment(
            PersistedJitOfflineHold {
                payment_hash: Hash256::from([99u8; 32]),
                peer,
                deadline_ms: 50_000,
                held_at_ms: 20_000,
                needs_jit_open: true,
            },
            vec![]
        )
        .is_err());

    // detach_with_bucket cleans up offline holds, waking state, and upstream quota.
    session.mark_offline_hold_waking(hash1);
    assert!(session.is_offline_hold_waking(&hash1));
    let (detached_peer, _, _) = session.detach_with_bucket(hash1);
    assert_eq!(detached_peer, Some(peer));
    assert!(!session.is_held_offline(hash1));
    assert!(!session.is_offline_hold_waking(&hash1));
    // Verify upstream1 slot was released by filling MAX_JIT_OFFLINE_HOLDS_PER_UPSTREAM entries.
    let mut quota_session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        offline_hold_seconds: 60,
        registration_ttl_seconds: 60,
        ..JitChannelConfig::default()
    });
    let quota_hash = Hash256::from([0x11u8; 32]);
    assert_eq!(
        quota_session.hold_offline_payment(
            PersistedJitOfflineHold {
                payment_hash: quota_hash,
                peer,
                deadline_ms: 50_000,
                held_at_ms: 10_000,
                needs_jit_open: true,
            },
            vec![upstream1]
        ),
        Ok(true)
    );
    let _ = quota_session.detach_with_bucket(quota_hash);
    for i in 0..MAX_JIT_OFFLINE_HOLDS_PER_UPSTREAM {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&(i as u32).to_be_bytes());
        bytes[4] = 0x33;
        assert_eq!(
            quota_session.hold_offline_payment(
                PersistedJitOfflineHold {
                    payment_hash: Hash256::from(bytes),
                    peer: gen_rand_fiber_public_key(),
                    deadline_ms: 50_000,
                    held_at_ms: 10_000,
                    needs_jit_open: false,
                },
                vec![upstream1]
            ),
            Ok(true)
        );
    }

    // Per-upstream cap prevents one sender from exhausting all global hold slots.
    let mut up_session = JitSession::new(JitChannelConfig {
        service_enabled: true,
        offline_hold_seconds: 60,
        registration_ttl_seconds: 60,
        ..JitChannelConfig::default()
    });
    let attacker_upstream = gen_rand_fiber_public_key();
    for i in 0..MAX_JIT_OFFLINE_HOLDS_PER_UPSTREAM {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&(i as u32).to_be_bytes());
        bytes[4] = 0x55;
        assert_eq!(
            up_session.hold_offline_payment(
                PersistedJitOfflineHold {
                    payment_hash: Hash256::from(bytes),
                    peer: gen_rand_fiber_public_key(),
                    deadline_ms: 50_000,
                    held_at_ms: 10_000,
                    needs_jit_open: false,
                },
                vec![attacker_upstream]
            ),
            Ok(true)
        );
    }
    assert!(up_session
        .hold_offline_payment(
            PersistedJitOfflineHold {
                payment_hash: Hash256::from([0x77u8; 32]),
                peer: gen_rand_fiber_public_key(),
                deadline_ms: 50_000,
                held_at_ms: 10_000,
                needs_jit_open: false,
            },
            vec![attacker_upstream]
        )
        .is_err());

    // Total cap is enforced across peers.
    for i in 0..MAX_JIT_OFFLINE_HOLDS_TOTAL {
        let mut bytes = [0u8; 32];
        bytes[..4].copy_from_slice(&(i as u32).to_be_bytes());
        bytes[4] = 0xAA;
        let p = gen_rand_fiber_public_key();
        let res = session.hold_offline_payment(
            PersistedJitOfflineHold {
                payment_hash: Hash256::from(bytes),
                peer: p,
                deadline_ms: 50_000,
                held_at_ms: 10_000,
                needs_jit_open: true,
            },
            vec![],
        );
        if i < MAX_JIT_OFFLINE_HOLDS_TOTAL - (MAX_JIT_OFFLINE_HOLDS_PER_PEER - 1) {
            assert_eq!(res, Ok(true));
        } else {
            assert!(res.is_err());
        }
    }
}

#[test]
fn store_jit_offline_prefixes_roundtrip_and_validate_with_udt_script() {
    use crate::fiber::graph::NetworkGraphStateStore;
    use fiber_types::{
        PersistedJitAssetRegistration, PersistedJitOfflineHold, PersistedJitPeerRegistrations,
    };

    let (store, _tmp_dir) = crate::tests::test_utils::generate_store();
    let peer = gen_rand_fiber_public_key();
    let udt_script = Script::new_builder().args([0xABu8; 32]).build();
    let record = PersistedJitPeerRegistrations {
        peer,
        assets: vec![
            PersistedJitAssetRegistration {
                funding_udt_type_script: None,
                max_amount: 100_000,
                open_fee: 1_000,
                min_amount: 500,
                self_funded_reserve: true,
                receiver_pays_open_fee: false,
                expires_at_ms: 999_999,
            },
            PersistedJitAssetRegistration {
                funding_udt_type_script: Some(udt_script),
                max_amount: 50_000,
                open_fee: 0,
                min_amount: 1,
                self_funded_reserve: false,
                receiver_pays_open_fee: false,
                expires_at_ms: 888_888,
            },
        ],
        registered_at_ms: 1_000,
        expires_at_ms: 999_999,
    };
    let hash = Hash256::from([0xCCu8; 32]);
    let hold = PersistedJitOfflineHold {
        payment_hash: hash,
        peer,
        deadline_ms: 50_000,
        held_at_ms: 10_000,
        needs_jit_open: true,
    };
    store.insert_jit_registration(record.clone());
    store.insert_jit_offline_hold(hold.clone());
    assert_eq!(store.get_jit_registration(&peer), Some(record.clone()));
    assert_eq!(store.iter_jit_registrations(), vec![record.clone()]);
    assert_eq!(store.get_jit_offline_hold(&hash), Some(hold.clone()));
    assert_eq!(store.iter_jit_offline_holds(), vec![hold.clone()]);
    #[cfg(not(target_arch = "wasm32"))]
    let store = {
        drop(store);
        assert!(crate::store::store_impl::check_validate(_tmp_dir.as_ref()).is_ok());
        let reopened =
            crate::store::store_impl::open_store(_tmp_dir.as_ref()).expect("reopen store");
        assert_eq!(reopened.get_jit_registration(&peer), Some(record));
        assert_eq!(reopened.get_jit_offline_hold(&hash), Some(hold));
        reopened
    };
    store.delete_jit_registration(&peer);
    store.delete_jit_offline_hold(&hash);
    assert!(store.get_jit_registration(&peer).is_none());
    assert!(store.get_jit_offline_hold(&hash).is_none());
}

fn jit_registration_for_test(
    max_amount: u128,
    open_fee: u128,
    min_amount: u128,
    self_funded_reserve: bool,
    receiver_pays_open_fee: bool,
) -> crate::fiber::jit::JitRegistration {
    crate::fiber::jit::JitRegistration {
        funding_udt_type_script: None,
        max_amount,
        open_fee,
        min_amount,
        self_funded_reserve,
        receiver_pays_open_fee,
    }
}
