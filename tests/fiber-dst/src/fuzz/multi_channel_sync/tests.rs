use crate::fuzz::{DeterministicFuzzer, FuzzRunner};

use super::{
    run_exhaustigen_small_world, MultiChannelSyncFuzzer, MultiChannelWorld, NonceBinding,
    SettlementStatus,
};

#[test]
fn multi_channel_sync_registered_in_fuzz_runner() {
    let fuzzer = FuzzRunner::find_fuzzer("multi_channel_sync")
        .expect("multi_channel_sync must be registered in FuzzRunner");
    assert_eq!(fuzzer.name(), "multi_channel_sync");
    assert!(fuzzer.default_smoke_steps() >= 1_000);
}

#[test]
fn multi_channel_sync_determinism_3x() {
    let fuzzer = MultiChannelSyncFuzzer;
    let report = FuzzRunner::verify_determinism_3x(&fuzzer, 42, 400).unwrap();
    assert_eq!(report.fuzzer, "multi_channel_sync");
    assert_eq!(report.steps, 400);
    assert!(report.invariants_checked >= 400);
    assert!(
        report.metrics.get("tlcs_added").copied().unwrap_or(0) > 0,
        "fuzzer must exercise real TLCs: {:?}",
        report.metrics
    );
    assert!(
        report
            .metrics
            .get("commitments_signed")
            .copied()
            .unwrap_or(0)
            > 0,
        "fuzzer must exercise V2 commitment rounds: {:?}",
        report.metrics
    );
    assert!(
        report
            .metrics
            .get("unique_nonces_tracked")
            .copied()
            .unwrap_or(0)
            > 0,
        "fuzzer must track real MuSig2 nonces: {:?}",
        report.metrics
    );
}

#[test]
fn multi_channel_sync_covers_all_topologies_and_mpp() {
    let fuzzer = MultiChannelSyncFuzzer;
    let mut saw_mpp = false;
    let mut saw_crash = false;
    let mut saw_reestablish = false;
    for seed in 1..=12u64 {
        let report = fuzzer.run(seed, 300).unwrap();
        if report
            .metrics
            .get("mpp_splits_started")
            .copied()
            .unwrap_or(0)
            > 0
        {
            saw_mpp = true;
        }
        if report.metrics.get("node_crashes").copied().unwrap_or(0) > 0 {
            saw_crash = true;
        }
        if report
            .metrics
            .get("reestablishes_sent")
            .copied()
            .unwrap_or(0)
            > 0
        {
            saw_reestablish = true;
        }
    }
    assert!(saw_mpp, "seeds 1..=12 must exercise diamond MPP splits");
    assert!(saw_crash, "seeds 1..=12 must exercise node crashes");
    assert!(
        saw_reestablish,
        "seeds 1..=12 must exercise ReestablishChannelV2"
    );
}

#[test]
fn exhaustigen_small_world_2hop_exhaustive_interleavings() {
    let interleavings = run_exhaustigen_small_world()
        .expect("all reachable 2-hop interleavings must satisfy all 4 invariants");
    println!("exhaustigen_small_world_2hop interleavings={interleavings}");
    assert!(
        interleavings >= 60,
        "expected exhaustive 2-hop space >= 60 interleavings, got {interleavings}"
    );
}

#[test]
fn multi_channel_sync_smoke_throughput_and_report() {
    let fuzzer = MultiChannelSyncFuzzer;
    let steps = fuzzer.default_smoke_steps();
    let start = std::time::Instant::now();
    let report = FuzzRunner::run_one(&fuzzer, 1, steps).unwrap();
    let elapsed = start.elapsed();
    let throughput = (steps as f64) / elapsed.as_secs_f64().max(1e-9);
    println!(
        "multi_channel_sync smoke: steps={} elapsed_ms={} throughput={:.1} steps/s invariants={} digest={}",
        report.steps,
        elapsed.as_millis(),
        throughput,
        report.invariants_checked,
        &report.state_digest[..16],
    );
    assert_eq!(report.steps, steps);
    assert!(report.invariants_checked >= steps as u64);
}

// --- Sabotage Proofs (Anti-Hollow Negative Tests) ---

#[test]
fn sabotage_balance_conservation_leak_is_caught() {
    let mut world = MultiChannelWorld::new_small_world_2hop(101);
    let _ = world
        .initiate_relay_payment(vec![(0, 0), (1, 0)], 5_000)
        .unwrap();
    world.check_all_invariants().unwrap();

    // Inject a 1-shannon balance leak on channel 0 endpoint 0.
    world.channels[0].endpoints[0].to_local_amount -= 1;
    let err = world
        .check_all_invariants()
        .expect_err("1-shannon balance leak must be caught by Invariant #1");
    assert!(
        err.to_string().contains("balance conservation"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn sabotage_commitment_number_regression_is_caught() {
    let mut world = MultiChannelWorld::new_small_world_2hop(102);
    let _ = world
        .initiate_relay_payment(vec![(0, 0), (1, 0)], 5_000)
        .unwrap();
    world.deliver_until_idle(64).unwrap();
    world.check_all_invariants().unwrap();

    // Inject a commitment number regression (e.g., stale snapshot restored after crash).
    assert!(
        world.channels[0].endpoints[0]
            .commitment_numbers
            .get_local()
            > 1,
        "expected local commitment number to advance"
    );
    world.channels[0].endpoints[0].commitment_numbers.local -= 1;
    let err = world
        .check_all_invariants()
        .expect_err("commitment number regression must be caught by Invariant #2");
    assert!(
        err.to_string().contains("commitment number monotonicity"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn sabotage_half_settled_relay_deadlock_is_caught() {
    let mut world = MultiChannelWorld::new_small_world_2hop(103);
    let pid = world
        .initiate_relay_payment(vec![(0, 0), (1, 0)], 5_000)
        .unwrap();
    world.deliver_until_idle(64).unwrap();
    world.check_all_invariants().unwrap();

    // Sabotage 1: Downstream leg Fulfilled while upstream leg is stuck InFlight -> liveness catches it.
    world.payments.get_mut(&pid).unwrap().legs[0].status = SettlementStatus::InFlight;
    world.payments.get_mut(&pid).unwrap().legs[1].status = SettlementStatus::Fulfilled;
    let err = world
        .verify_final_liveness()
        .expect_err("half-settled relay deadlock must be caught by Invariant #3");
    assert!(
        err.to_string().contains("cross-channel sync"),
        "unexpected error: {err:#}"
    );

    // Sabotage 2: Mixed Fulfilled/Failed legs -> per-step check catches it immediately.
    world.payments.get_mut(&pid).unwrap().legs[0].status = SettlementStatus::Failed;
    let err2 = world
        .check_all_invariants()
        .expect_err("inconsistent Fulfilled/Failed relay must be caught immediately");
    assert!(
        err2.to_string().contains("cross-channel sync"),
        "unexpected error: {err2:#}"
    );
}

#[test]
fn sabotage_musig2_nonce_reuse_is_caught() {
    let mut world = MultiChannelWorld::new_small_world_2hop(104);
    world.check_all_invariants().unwrap();

    // Grab a real already-used MuSig2 PubNonce from the ledger and attempt to reuse it on a
    // distinct commitment signing round.
    let reused_nonce = *world.nonce_ledger.keys().next().unwrap();
    let ch_id = world.channels[0].channel_id;
    let err = world
        .record_nonce_use(
            reused_nonce,
            NonceBinding {
                channel_id: ch_id,
                side: 0,
                commitment_number: 999,
                purpose: 0,
                signing_round: 9_999,
            },
        )
        .expect_err(
            "MuSig2 nonce reuse across distinct signing rounds must be caught by Invariant #4",
        );
    assert!(
        err.to_string().contains("MuSig2 nonce reuse"),
        "unexpected error: {err:#}"
    );
    // And check_all_invariants() also persists/reports the violation.
    let err2 = world
        .check_all_invariants()
        .expect_err("check_all_invariants must report recorded MuSig2 nonce reuse");
    assert!(
        err2.to_string().contains("MuSig2 nonce reuse"),
        "unexpected error: {err2:#}"
    );
}
