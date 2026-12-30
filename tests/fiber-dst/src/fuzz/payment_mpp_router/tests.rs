use ckb_types::packed::OutPoint;
use fnn::fiber::config::{MAX_PAYMENT_TLC_EXPIRY_LIMIT, MIN_TLC_EXPIRY_DELTA};
use fnn::fiber::graph::NetworkGraph;
use fnn::fiber::payment::{PaymentSessionExt, SendPaymentDataBuilder};
use fnn::fiber::{Hash256, HashAlgorithm, PaymentHopData, PaymentSession, Privkey};

use super::{
    verify_dry_run_side_effect_free, verify_mpp_parts_sum, verify_route_invariants, DryRunSnapshot,
    InMemoryGraphStore, PaymentMppRouterFuzzer,
};
use crate::fuzz::FuzzRunner;

#[test]
fn payment_mpp_router_positive_run_succeeds() {
    let fuzzer = PaymentMppRouterFuzzer;
    let report = FuzzRunner::run_one(&fuzzer, 42, 128).expect("positive run must pass");
    assert_eq!(report.fuzzer, "payment_mpp_router");
    assert_eq!(report.steps, 128);
    assert!(report.invariants_checked >= 64);
    assert!(
        report.metrics.get("dry_runs_checked").copied().unwrap_or(0) > 0,
        "must exercise dry_run side-effect checks: {:?}",
        report.metrics
    );
    assert!(
        report.metrics.get("mpp_routes_ok").copied().unwrap_or(0)
            + report.metrics.get("single_routes_ok").copied().unwrap_or(0)
            > 0,
        "must successfully build routes: {:?}",
        report.metrics
    );
}

#[test]
fn payment_mpp_router_verify_determinism_3x() {
    let fuzzer = PaymentMppRouterFuzzer;
    let report = FuzzRunner::verify_determinism_3x(&fuzzer, 2025, 64)
        .expect("3x determinism check must pass");
    assert_eq!(report.state_digest.len(), 64);
}

#[test]
fn sabotage_mpp_parts_sum_overpay_is_caught() {
    let source = Privkey::from(secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap()).pubkey();
    let target = Privkey::from(secp256k1::SecretKey::from_slice(&[2u8; 32]).unwrap()).pubkey();
    let store = InMemoryGraphStore::default();
    let req = SendPaymentDataBuilder::new(target, 1_000, Hash256::from([9u8; 32]))
        .max_fee_amount(Some(100))
        .allow_mpp(true)
        .max_parts(Some(2))
        .build()
        .expect("valid request");
    let session = PaymentSession::new_session(&store, req, 3);

    let make_attempt = |id: u64, recv_amount: u128| {
        let hops = vec![
            PaymentHopData {
                amount: recv_amount + 10,
                expiry: 1_700_000_200_000,
                payment_preimage: None,
                hash_algorithm: HashAlgorithm::CkbHash,
                funding_tx_hash: Hash256::from([id as u8; 32]),
                next_hop: Some(target),
                custom_records: None,
            },
            PaymentHopData {
                amount: recv_amount,
                expiry: 1_700_000_100_000,
                payment_preimage: None,
                hash_algorithm: HashAlgorithm::CkbHash,
                funding_tx_hash: Hash256::default(),
                next_hop: None,
                custom_records: None,
            },
        ];
        session.new_attempt(id, source, target, hops)
    };

    // Sabotage: two parts sum to 1_001 instead of target 1_000.
    let bad_parts = vec![make_attempt(1, 500), make_attempt(2, 501)];
    let err = verify_mpp_parts_sum(&bad_parts, 1_000, 2, Some(100))
        .expect_err("MPP overpay must be caught");
    assert!(
        err.to_string().contains("MPP exact sum violated"),
        "unexpected error: {err}"
    );
}

#[test]
fn sabotage_inverted_hop_expiry_is_caught() {
    let source = Privkey::from(secp256k1::SecretKey::from_slice(&[1u8; 32]).unwrap()).pubkey();
    let target = Privkey::from(secp256k1::SecretKey::from_slice(&[2u8; 32]).unwrap()).pubkey();
    let store = InMemoryGraphStore::default();
    let graph = NetworkGraph::new(store, source, true);
    let now_ms = 1_700_000_000_000u64;

    // Sabotage: hop[0].expiry < hop[1].expiry (inverted monotonicity).
    let bad_hops = vec![
        PaymentHopData {
            amount: 1_010,
            expiry: now_ms + MIN_TLC_EXPIRY_DELTA,
            payment_preimage: None,
            hash_algorithm: HashAlgorithm::CkbHash,
            funding_tx_hash: Hash256::default(),
            next_hop: Some(target),
            custom_records: None,
        },
        PaymentHopData {
            amount: 1_000,
            expiry: now_ms + MIN_TLC_EXPIRY_DELTA + 60_000,
            payment_preimage: None,
            hash_algorithm: HashAlgorithm::CkbHash,
            funding_tx_hash: Hash256::default(),
            next_hop: None,
            custom_records: None,
        },
    ];

    let err = verify_route_invariants(
        &bad_hops,
        &graph,
        Some(100),
        now_ms,
        MIN_TLC_EXPIRY_DELTA,
        MAX_PAYMENT_TLC_EXPIRY_LIMIT,
    )
    .expect_err("inverted hop expiry must be caught");
    assert!(
        err.to_string().contains("expiry monotonicity violated"),
        "unexpected error: {err}"
    );
}

#[test]
fn sabotage_dry_run_mutation_is_caught() {
    let before = DryRunSnapshot {
        session_count: 1,
        attempt_count: 2,
        history_count: 3,
        message_count: 10,
        channel_count: 4,
        node_count: 5,
        latest_cursor: Default::default(),
        channel_capacities: vec![(OutPoint::default(), 10_000)],
        history_digest: "aa".repeat(32),
    };
    let mut after = before.clone();
    after.attempt_count = 3; // Sabotage: dry_run leaked an attempt into store!

    let err = verify_dry_run_side_effect_free(&before, &after)
        .expect_err("dry_run side effect must be caught");
    assert!(
        err.to_string().contains("dry_run mutated state"),
        "unexpected error: {err}"
    );
}
