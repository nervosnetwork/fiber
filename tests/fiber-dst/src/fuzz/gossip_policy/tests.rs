use fnn::fiber::gossip_policy::ByteRateLimitConfig;
use fnn::fiber::Privkey;

use super::{
    verify_ban_state, verify_channel_update_burst_bound, verify_outbound_rate_and_bounds,
    verify_timestamp_decision, GossipPolicyFuzzer, TimestampWindowVerdict,
    MAX_GOSSIP_FUTURE_DRIFT_MS,
};
use crate::fuzz::FuzzRunner;

#[test]
fn gossip_policy_positive_run_succeeds() {
    let fuzzer = GossipPolicyFuzzer;
    let report = FuzzRunner::run_one(&fuzzer, 42, 1_000).expect("positive run must pass");
    assert_eq!(report.fuzzer, "gossip_policy");
    assert_eq!(report.steps, 1_000);
    assert!(report.invariants_checked >= 1_000);
    assert!(
        report.metrics.get("bans_triggered").copied().unwrap_or(0) > 0,
        "must trigger bans: {:?}",
        report.metrics
    );
    assert!(
        report
            .metrics
            .get("ts_future_rejected")
            .copied()
            .unwrap_or(0)
            > 0
            && report
                .metrics
                .get("ts_stale_rejected")
                .copied()
                .unwrap_or(0)
                > 0,
        "must exercise future and stale timestamp rejections: {:?}",
        report.metrics
    );
}

#[test]
fn gossip_policy_verify_determinism_3x() {
    let fuzzer = GossipPolicyFuzzer;
    let report = FuzzRunner::verify_determinism_3x(&fuzzer, 9001, 500)
        .expect("3x determinism check must pass");
    assert_eq!(report.state_digest.len(), 64);
}

#[test]
fn sabotage_future_timestamp_accepted_is_caught() {
    let now_ms = 1_700_000_000_000u64;
    let future_ts = now_ms + MAX_GOSSIP_FUTURE_DRIFT_MS + 1;
    let err = verify_timestamp_decision(future_ts, now_ms, TimestampWindowVerdict::Accepted)
        .expect_err("accepting a future timestamp past drift window must fail");
    assert!(
        err.to_string().contains("gossip timestamp window mismatch"),
        "unexpected error: {err}"
    );
}

#[test]
fn sabotage_expired_ban_still_active_is_caught() {
    let peer = Privkey::from(secp256k1::SecretKey::from_slice(&[7u8; 32]).unwrap()).pubkey();
    let ban_until = 1_700_000_010_000u64;
    let now_after_expiry = ban_until;
    let err = verify_ban_state(peer, now_after_expiry, true, Some(ban_until), false)
        .expect_err("expired ban still reported active must fail");
    assert!(
        err.to_string().contains("gossip ban state mismatch"),
        "unexpected error: {err}"
    );
}

#[test]
fn sabotage_channel_update_burst_overflow_is_caught() {
    let err = verify_channel_update_burst_bound(4, 4, true)
        .expect_err("allowing (burst+1)-th channel update at same timestamp must fail");
    assert!(
        err.to_string().contains("exceeded burst bound"),
        "unexpected error: {err}"
    );
}

#[test]
fn sabotage_outbound_oversized_message_allowed_is_caught() {
    let global = ByteRateLimitConfig {
        rate_bytes_per_sec: 10_000,
        burst_bytes: 20_000,
    };
    let peer = ByteRateLimitConfig {
        rate_bytes_per_sec: 5_000,
        burst_bytes: 10_000,
    };
    let err = verify_outbound_rate_and_bounds(true, 10_001, &global, &peer, 1, 10)
        .expect_err("allowing message larger than peer burst_bytes must fail");
    assert!(
        err.to_string()
            .contains("outbound peer rate limit violated"),
        "unexpected error: {err}"
    );
}
