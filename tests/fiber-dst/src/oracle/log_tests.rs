use std::process::Command;

use super::{decode_64_hex, with_error_oracle, CoverageTracker, LogSecrets};

fn check_secret_event(secret: &str, emit: impl FnOnce()) {
    with_error_oracle(|oracle| {
        oracle.register_secrets(&[("test".to_owned(), secret.to_owned())]);
        emit();
        let error = oracle
            .check(false, &CoverageTracker::default())
            .expect_err("the secret oracle must detect the event's secret");
        assert!(error
            .to_string()
            .contains("SecretHygieneOracle caught secret leak"));
    });
}

#[test]
fn dependency_logs_are_scanned_regardless_of_rust_log() {
    const CHILD: &str = "FIBER_DST_ORACLE_LOG_TEST_CHILD";
    const INFO_SECRET: &str = "synthetic-hyper-info-secret";
    const DEBUG_SECRET: &str = "synthetic-hyper-debug-secret";
    const TRACE_SECRET: &str = "synthetic-tokio-trace-secret";
    if std::env::var_os(CHILD).is_some() {
        check_secret_event(INFO_SECRET, || {
            tracing::info!(target: "hyper::client", "{INFO_SECRET}");
        });
        check_secret_event(DEBUG_SECRET, || {
            tracing::debug!(target: "hyper::client", "{DEBUG_SECRET}");
        });
        check_secret_event(TRACE_SECRET, || {
            tracing::trace!(target: "tokio", "{TRACE_SECRET}");
        });
        check_secret_event("synthetic-tower-warn-secret", || {
            tracing::warn!(target: "tower", "synthetic-tower-warn-secret");
        });
        check_secret_event("synthetic-fiber-trace-secret", || {
            tracing::trace!(target: "fnn::fiber", "synthetic-fiber-trace-secret");
        });
        return;
    }

    // Test the real environment lookup without changing the environment of parallel tests.
    const VERBOSE: &str = "hyper=debug,tokio=trace";
    for rust_log in [None, Some("off"), Some(VERBOSE)] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "oracle::log_tests::dependency_logs_are_scanned_regardless_of_rust_log",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env_remove("RUST_LOG");
        if let Some(rust_log) = rust_log {
            command.env("RUST_LOG", rust_log);
        }
        let output = command.output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "RUST_LOG={rust_log:?}\n{stdout}\n{stderr}"
        );
        for secret in [INFO_SECRET, DEBUG_SECRET, TRACE_SECRET] {
            assert_eq!(
                stderr.contains(secret),
                rust_log == Some(VERBOSE),
                "RUST_LOG={rust_log:?}\n{stderr}"
            );
        }
    }
}

#[test]
fn registered_hex_substrings_and_late_hex_tokens_keep_their_matching_rules() {
    let secret = "ab".repeat(32);
    let mut logs = LogSecrets::default();
    logs.register(&[("registered".to_owned(), secret.clone())]);
    assert_eq!(logs.scan(&format!("f{secret}f")), Some("registered"));
    let bytes = decode_64_hex(secret.as_bytes()).unwrap();
    assert!(!logs.logged_hex.contains(&bytes));

    // Registered 64-hex matching is case insensitive so uppercase `{:X}` leaks (both standalone
    // and embedded inside longer hex runs) are caught, and long hex runs (`>64` chars) are
    // retained without silent 4096-entry truncation for post-run unpaid-preimage audits.
    assert!(logs.logged_long_hex.iter().any(|s| s.contains(&secret)));
    assert_eq!(
        logs.scan(&format!("FF{}FF", secret.to_ascii_uppercase())),
        Some("registered")
    );
    assert_eq!(logs.scan(&secret.to_ascii_uppercase()), Some("registered"));
    assert!(logs.logged_hex.contains(&bytes));
    assert_eq!(logs.scan(&secret), Some("registered"));
}

#[test]
fn coverage_guided_fault_profile_matches_registered_swarm_probes() {
    use crate::scenario::FaultProfile;

    let mut matched_wt = false;
    let mut matched_reorg = false;
    let mut matched_relay = false;
    for &probe in super::SWARM_COVERAGE_PROBES {
        let single = vec![probe.to_owned()];
        // Probe single-element guidance across multiple seeds: a matched probe must deterministically
        // bias every seed to the matching specialized profile.
        let p0 = FaultProfile::choose_coverage_guided(1, &single);
        let p1 = FaultProfile::choose_coverage_guided(2, &single);
        let p2 = FaultProfile::choose_coverage_guided(3, &single);
        if p0 == p1 && p1 == p2 {
            match p0 {
                FaultProfile::WatchtowerHostile => matched_wt = true,
                FaultProfile::ChainReorgStress => matched_reorg = true,
                FaultProfile::RelayCrashStorm => matched_relay = true,
                FaultProfile::Balanced => {}
            }
        }
    }
    assert!(
        matched_wt,
        "SWARM_COVERAGE_PROBES must contain at least one WatchtowerHostile-guided probe"
    );
    assert!(
        matched_reorg,
        "SWARM_COVERAGE_PROBES must contain at least one ChainReorgStress-guided probe"
    );
    assert!(
        matched_relay,
        "SWARM_COVERAGE_PROBES must contain at least one RelayCrashStorm-guided probe"
    );
}
