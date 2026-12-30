//! Unit tests and negative sabotage proofs for [`super::InvariantEngine`].

use std::collections::BTreeSet;

use ckb_types::packed::{Byte32, OutPoint};
use ckb_types::prelude::Entity;
use fiber_store::StorageBackend as _;
use fnn::fiber::graph::NetworkGraphStateStore;
use fnn::fiber::payment::{PaymentSessionExt, SendPaymentDataBuilder};
use fnn::fiber::{ChannelState, Hash256, PaymentSession, Privkey};
use fnn::fiber_types::{
    Attempt, AttemptStatus, CloseFlags, CommitmentNumbers, NegotiatingFundingFlags,
    PaymentSessionKey, SessionRoute, SessionRouteNode, ShuttingDownFlags,
};
use fnn::simulation;
use fnn::store::{open_store_with_migration, Store};

use super::{ChannelObservation, ChannelScope, InvariantEngine, InvariantFamily};

#[allow(clippy::too_many_arguments)]
fn make_obs(
    channel_id: Hash256,
    state: ChannelState,
    local_commit: u64,
    remote_commit: u64,
    to_local: u128,
    to_remote: u128,
    offered: u128,
    received: u128,
    confirmed_funding: Option<u128>,
) -> ChannelObservation {
    ChannelObservation {
        channel_id,
        state,
        commitment_numbers: CommitmentNumbers {
            local: local_commit,
            remote: remote_commit,
        },
        to_local_amount: to_local,
        to_remote_amount: to_remote,
        offered_tlc_balance: Some(offered),
        received_tlc_balance: Some(received),
        confirmed_funding_amount: confirmed_funding,
        is_udt: false,
        total_reserved_ckb: 6_200_000_000,
        confirmed_funding_ckb_capacity: confirmed_funding.map(|f| f + 6_200_000_000),
    }
}

fn open_temp_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_store_with_migration(
        dir.path(),
        true,
        fnn::fiber::config::DEFAULT_STORE_CHANNEL_CACHE_CAPACITY,
        Box::new(|_| true),
        Box::new(|_| {}),
    )
    .expect("open store");
    (dir, store)
}

#[test]
fn valid_tick_progression_passes_with_zero_false_positives() {
    let mut engine = InvariantEngine::new();
    let ch = Hash256::from([0x11; 32]);
    let scope = ChannelScope::Node(0);

    // Opening -> ChannelReady -> in-flight TLC -> settled -> ShuttingDown -> Closed
    let steps = [
        make_obs(
            ch,
            ChannelState::NegotiatingFunding(NegotiatingFundingFlags::OUR_INIT_SENT),
            0,
            0,
            1_000,
            0,
            0,
            0,
            None,
        ),
        make_obs(
            ch,
            ChannelState::ChannelReady,
            0,
            0,
            1_000,
            0,
            0,
            0,
            Some(1_000),
        ),
        // Offer 300 TLC (to_local still includes offered TLCs)
        make_obs(
            ch,
            ChannelState::ChannelReady,
            1,
            0,
            1_000,
            0,
            300,
            0,
            Some(1_000),
        ),
        // Fulfill 300 TLC -> balance shifts 700 / 300
        make_obs(
            ch,
            ChannelState::ChannelReady,
            2,
            1,
            700,
            300,
            0,
            0,
            Some(1_000),
        ),
        // Receive 100 TLC while shutting down
        make_obs(
            ch,
            ChannelState::ShuttingDown(ShuttingDownFlags::empty()),
            2,
            2,
            700,
            300,
            0,
            100,
            Some(1_000),
        ),
        // Cooperatively closed
        make_obs(
            ch,
            ChannelState::Closed(CloseFlags::COOPERATIVE),
            3,
            3,
            800,
            200,
            0,
            0,
            Some(1_000),
        ),
    ];

    for (tick, obs) in steps.iter().enumerate() {
        engine
            .check_channel_observation(tick as u64, scope.clone(), obs)
            .expect("valid tick progression must pass");
    }
    assert!(engine.violations().is_empty());
}

#[test]
fn sabotage_transient_conservation_violation_caught_even_if_repaired_next_tick() {
    let mut engine = InvariantEngine::new();
    let ch = Hash256::from([0x22; 32]);
    let scope = ChannelScope::Node(0);

    // Tick 1: healthy ChannelReady with 1000 total
    let healthy = make_obs(
        ch,
        ChannelState::ChannelReady,
        1,
        1,
        600,
        400,
        100,
        50,
        Some(1_000),
    );
    engine
        .check_channel_observation(1, scope.clone(), &healthy)
        .unwrap();

    // Tick 2: transient mid-flight inflation (+50 shannons created out of thin air)
    let inflated = make_obs(
        ch,
        ChannelState::ChannelReady,
        2,
        1,
        650,
        400,
        100,
        50,
        Some(1_000),
    );
    let err = engine
        .check_channel_observation(2, scope.clone(), &inflated)
        .expect_err("transient inflation must be caught immediately on tick 2");
    assert!(err.to_string().contains("Conservation"));

    // Tick 3: even if a subsequent tick repairs balances back to 600/400, the violation
    // was already caught and remains permanently recorded on the engine.
    let repaired = make_obs(
        ch,
        ChannelState::ChannelReady,
        3,
        2,
        600,
        400,
        0,
        0,
        Some(1_000),
    );
    engine
        .check_channel_observation(3, scope.clone(), &repaired)
        .unwrap();
    assert_eq!(engine.violations().len(), 1);
    assert_eq!(engine.violations()[0].tick, 2);
    assert_eq!(engine.violations()[0].family, InvariantFamily::Conservation);

    // Sabotage 1b: offered TLC exceeding to_local_amount (underflow)
    let underflow = make_obs(
        ch,
        ChannelState::ChannelReady,
        4,
        2,
        200,
        800,
        250,
        0,
        Some(1_000),
    );
    let err = engine
        .check_channel_observation(4, scope, &underflow)
        .expect_err("offered TLC > to_local_amount must be caught");
    assert!(err.to_string().contains("exceeds to_local_amount"));
}

#[test]
fn sabotage_transient_shadow_monotonicity_regression_caught_even_if_healed() {
    let mut engine = InvariantEngine::new();
    let ch = Hash256::from([0x33; 32]);
    let scope = ChannelScope::Node(1);

    // Tick 1: ChannelReady at commit (5, 4)
    engine
        .check_channel_observation(
            1,
            scope.clone(),
            &make_obs(
                ch,
                ChannelState::ChannelReady,
                5,
                4,
                500,
                500,
                0,
                0,
                Some(1_000),
            ),
        )
        .unwrap();

    // Tick 2: transient local commitment number regression (5 -> 4)
    let regressed_commit = make_obs(
        ch,
        ChannelState::ChannelReady,
        4,
        4,
        500,
        500,
        0,
        0,
        Some(1_000),
    );
    let err = engine
        .check_channel_observation(2, scope.clone(), &regressed_commit)
        .expect_err("commitment number regression must be caught immediately");
    assert!(err
        .to_string()
        .contains("local commitment number regressed"));

    // Tick 3: even if next tick advances to (6, 4) and closes, violation persists
    engine
        .check_channel_observation(
            3,
            scope.clone(),
            &make_obs(
                ch,
                ChannelState::Closed(CloseFlags::COOPERATIVE),
                6,
                4,
                500,
                500,
                0,
                0,
                Some(1_000),
            ),
        )
        .unwrap();

    // Tick 4: transient illegal ChannelState regression Closed(COOPERATIVE) -> ChannelReady
    let regressed_state = make_obs(
        ch,
        ChannelState::ChannelReady,
        6,
        4,
        500,
        500,
        0,
        0,
        Some(1_000),
    );
    let err = engine
        .check_channel_observation(4, scope, &regressed_state)
        .expect_err("Closed -> ChannelReady must be caught immediately");
    assert!(err.to_string().contains("illegal ChannelState transition"));

    assert_eq!(engine.violations().len(), 2);
    assert_eq!(
        engine.violations()[0].family,
        InvariantFamily::ShadowMonotonicity
    );
    assert_eq!(
        engine.violations()[1].family,
        InvariantFamily::ShadowMonotonicity
    );
}

#[test]
fn sabotage_musig2_nonce_reuse_caught_immediately() {
    let mut engine = InvariantEngine::new();
    let signer = vec![0x02; 33];
    let pubnonce = vec![0xAA; 66];
    let digest_a = Hash256::from([0x01; 32]);
    let digest_b = Hash256::from([0x02; 32]);

    // Same nonce for identical digest is idempotent
    engine
        .check_musig2_event(10, signer.clone(), pubnonce.clone(), digest_a)
        .unwrap();
    engine
        .check_musig2_event(11, signer.clone(), pubnonce.clone(), digest_a)
        .unwrap();

    // Sabotage: reusing the same pubnonce on a distinct message digest MUST fail immediately
    let err = engine
        .check_musig2_event(12, signer, pubnonce, digest_b)
        .expect_err("MuSig2 nonce reuse across distinct digests must be caught");
    assert!(err.to_string().contains("Musig2NonceUniqueness"));
    assert_eq!(engine.violations().len(), 1);
    assert_eq!(engine.violations()[0].tick, 12);

    // Also verify simulation hook integration inside a simulation context
    let sim_res = simulation::run(
        42,
        || Some(1_700_000_000_000),
        || {
            let mut eng = InvariantEngine::new();
            let raw_nonce = [0xBB; 66];
            simulation::record_musig2_partial_sign(raw_nonce, b"tx-context-1");
            assert_eq!(eng.check_musig2_simulation_reuses(1).unwrap(), 0);
            simulation::record_musig2_partial_sign(raw_nonce, b"tx-context-2");
            eng.check_musig2_simulation_reuses(2)
        },
    );
    let sim_err = sim_res.expect_err("simulation MuSig2 reuse must be caught on tick 2");
    assert!(sim_err
        .to_string()
        .contains("reused across distinct signing contexts"));
}

#[test]
fn sabotage_orphan_and_dangling_attempt_channel_index_caught_immediately() {
    let (_dir, store) = open_temp_store();
    let mut engine = InvariantEngine::new();
    let live_sessions = BTreeSet::new();

    // Clean store passes
    assert_eq!(
        engine
            .check_store_orphan_attempts(1, "node:A", &store, &live_sessions)
            .unwrap(),
        0
    );

    // Create a terminal (Failed) PaymentSession + Failed Attempt + dangling AttemptChannelIndex
    let payment_hash = Hash256::from([0x55; 32]);
    let session_key = PaymentSessionKey::from(payment_hash);
    let target = Privkey::from([1u8; 32]).pubkey();
    let req = SendPaymentDataBuilder::new(target, 100, payment_hash)
        .max_fee_amount(Some(10))
        .build()
        .expect("valid request");
    let mut session = PaymentSession::new_session(&store, req, 1);
    session.set_failed_status("simulated terminal failure");
    store.insert_payment_session(session);

    let outpoint = OutPoint::new(Byte32::new([0x77; 32]), 0);
    let mut attempt = Attempt {
        id: 1,
        try_limit: 1,
        tried_times: 1,
        hash: payment_hash,
        payment_hash,
        upstream_tlc_key: None,
        status: AttemptStatus::Failed,
        route: SessionRoute {
            nodes: vec![SessionRouteNode {
                pubkey: target,
                amount: 100,
                channel_outpoint: outpoint.clone(),
            }],
        },
        route_hops: vec![],
        session_key: [0u8; 32],
        last_error: None,
        created_at: 0,
        last_updated_at: 0,
        preimage: None,
    };
    store.insert_attempt(attempt.clone());

    // Inject raw ATTEMPT_CHANNEL_INDEX_PREFIX row for the terminal session (simulating leaked index)
    let mut index_key = Vec::with_capacity(77);
    index_key.push(fnn::fiber_types::schema::ATTEMPT_CHANNEL_INDEX_PREFIX);
    index_key.extend_from_slice(outpoint.as_slice());
    index_key.extend_from_slice(&session_key.storage_bytes());
    index_key.extend_from_slice(&attempt.id.to_le_bytes());
    store.put(index_key.clone(), []);

    // While a live PaymentActor owns session_key, dangling check waits for actor completion
    let mut active_actors = BTreeSet::new();
    active_actors.insert(session_key);
    assert_eq!(
        engine
            .check_store_orphan_attempts(2, "node:A", &store, &active_actors)
            .unwrap(),
        1
    );

    // Once PaymentActor is gone (empty live_sessions), dangling index row is caught IMMEDIATELY
    let err = engine
        .check_store_orphan_attempts(3, "node:A", &store, &live_sessions)
        .expect_err("dangling AttemptChannelIndex on terminal session must be caught");
    assert!(err.to_string().contains("dangling AttemptChannelIndex"));

    // Sabotage 3b: orphan AttemptChannelIndex without an Attempt row (attempt_id=99)
    attempt.id = 99;
    let mut orphan_key = Vec::with_capacity(77);
    orphan_key.push(fnn::fiber_types::schema::ATTEMPT_CHANNEL_INDEX_PREFIX);
    orphan_key.extend_from_slice(outpoint.as_slice());
    orphan_key.extend_from_slice(&session_key.storage_bytes());
    orphan_key.extend_from_slice(&attempt.id.to_le_bytes());
    store.delete(&index_key);
    store.put(orphan_key, []);

    let err = engine
        .check_store_orphan_attempts(4, "node:A", &store, &active_actors)
        .expect_err("orphan AttemptChannelIndex without Attempt must be caught even if actor live");
    assert!(err.to_string().contains("orphan AttemptChannelIndex"));
}

#[test]
fn invariant_engine_is_100_percent_deterministic() {
    let run_once = || {
        let mut engine = InvariantEngine::new();
        let ch_a = Hash256::from([0xA1; 32]);
        let ch_b = Hash256::from([0xB2; 32]);

        let _ = engine.check_channel_observation(
            1,
            ChannelScope::Node(0),
            &make_obs(
                ch_a,
                ChannelState::ChannelReady,
                1,
                1,
                500,
                500,
                0,
                0,
                Some(1_000),
            ),
        );
        let _ = engine.check_channel_observation(
            2,
            ChannelScope::Node(1),
            &make_obs(
                ch_b,
                ChannelState::ChannelReady,
                2,
                1,
                300,
                700,
                0,
                0,
                Some(1_000),
            ),
        );
        let _ = engine.check_channel_observation(
            3,
            ChannelScope::Node(0),
            &make_obs(
                ch_a,
                ChannelState::ChannelReady,
                0,
                1,
                550,
                500,
                0,
                0,
                Some(1_000),
            ),
        );
        let _ = engine.check_musig2_event(4, vec![1; 33], vec![2; 66], Hash256::from([3; 32]));
        let _ = engine.check_musig2_event(5, vec![1; 33], vec![2; 66], Hash256::from([4; 32]));
        engine.violations().to_vec()
    };

    let first = run_once();
    let second = run_once();
    assert_eq!(
        first, second,
        "InvariantEngine violations must be bit-for-bit deterministic"
    );
    assert_eq!(first.len(), 3);
}
