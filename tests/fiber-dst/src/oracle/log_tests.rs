use std::process::Command;

use super::{decode_64_hex, with_error_oracle, CoverageTracker, LogSecrets};

fn check_secret_event(secret: &str, emit: impl FnOnce()) {
    with_error_oracle(|oracle| {
        oracle.register_secrets(&[("test".to_owned(), secret.to_owned())]);
        emit();
        let error = oracle
            .check(0, &CoverageTracker::default())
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
    assert_eq!(logs.scan(&format!("f{secret}f"), false), Some("registered"));
    let bytes = decode_64_hex(secret.as_bytes()).unwrap();
    assert!(!logs.logged_hex.contains(&bytes));

    // Registered 64-hex matching is case insensitive so uppercase `{:X}` leaks (both standalone
    // and embedded inside longer hex runs) are caught, and long hex runs (`>64` chars) are
    // retained without silent 4096-entry truncation for post-run unpaid-preimage audits.
    assert!(logs.logged_long_hex.iter().any(|s| s.contains(&secret)));
    assert_eq!(
        logs.scan(&format!("FF{}FF", secret.to_ascii_uppercase()), false),
        Some("registered")
    );
    assert_eq!(
        logs.scan(&secret.to_ascii_uppercase(), false),
        Some("registered")
    );
    assert!(logs.logged_hex.contains(&bytes));
    assert_eq!(logs.scan(&secret, false), Some("registered"));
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

#[test]
fn mark_guard_enforces_expect_hit_and_expect_not_hit_inside_simulation() {
    fnn::simulation::run(1234, || Some(1_700_000_000_000), || {
        let hit_guard = super::MarkGuard::expect_hit("test:branch_a");
        let not_hit_guard = super::MarkGuard::expect_not_hit("test:branch_b");
        fnn::sim_mark!("test:branch_a");
        hit_guard.finish().expect("branch_a must be recorded");
        not_hit_guard.finish().expect("branch_b must remain unhit");

        // Negative / sabotage checks: missing expected hit and unexpected hit must both fail.
        let missing_hit = super::MarkGuard::expect_hit("test:never_called");
        assert!(
            missing_hit.finish().is_err(),
            "expect_hit must fail when production branch did not execute"
        );
        let unexpected_hit = super::MarkGuard::expect_not_hit("test:branch_a");
        fnn::sim_mark!("test:branch_a");
        assert!(
            unexpected_hit.finish().is_err(),
            "expect_not_hit must fail when forbidden branch executed"
        );
        assert_eq!(fnn::simulation::mark_count("test:branch_a"), 2);
    });
}

#[test]
fn store_all_prefix_invariants_reject_orphan_and_mismatched_rows() {
    use fiber_store::backend::{BatchWriter, StorageBackend};
    use fnn::fiber_types::schema::{
        CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX, CKB_INVOICE_STATUS_PREFIX, INVOICE_PREIMAGE_PREFIX,
    };
    use fnn::fiber_types::Hash256;
    use fnn::store::open_store;

    let dir = tempfile::tempdir().expect("tempdir");
    let store = open_store(dir.path().join("db")).expect("open store");
    fnn::simulation::verify_all_store_invariants(&store).expect("empty store is valid");

    // 1. Orphan CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX (49) without channel (0) must fail.
    let fake_cid = Hash256::from([0xAA; 32]);
    let k49 = [&[CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX][..], fake_cid.as_ref()].concat();
    {
        let mut batch = store.batch();
        batch.put(&k49, [1u8, 2, 3]);
        batch.commit();
    }
    let err49 = fnn::simulation::verify_all_store_invariants(&store)
        .expect_err("orphan prefix 49 must be rejected");
    assert!(
        err49.contains("CHANNEL_SHUTDOWN_SETTLEMENT_PREFIX (49)"),
        "unexpected error: {err49}"
    );
    {
        let mut batch = store.batch();
        batch.delete(&k49);
        batch.commit();
    }
    fnn::simulation::verify_all_store_invariants(&store).expect("cleaned store is valid");

    // 2. Orphan CKB_INVOICE_STATUS_PREFIX (34) without CKB_INVOICE_PREFIX (32) must fail.
    let fake_hash = Hash256::from([0xBB; 32]);
    let k34 = [&[CKB_INVOICE_STATUS_PREFIX][..], fake_hash.as_ref()].concat();
    {
        let mut batch = store.batch();
        batch.put(&k34, [0u8; 4]);
        batch.commit();
    }
    let err34 = fnn::simulation::verify_all_store_invariants(&store)
        .expect_err("orphan prefix 34 must be rejected");
    assert!(
        err34.contains("CKB_INVOICE_PREFIX (32) / CKB_INVOICE_STATUS_PREFIX (34)"),
        "unexpected error: {err34}"
    );
    {
        let mut batch = store.batch();
        batch.delete(&k34);
        batch.commit();
    }

    // 3. Dangling INVOICE_PREIMAGE_PREFIX (35) without invoice/preimage must fail.
    let k35 = [&[INVOICE_PREIMAGE_PREFIX][..], fake_hash.as_ref()].concat();
    {
        let mut batch = store.batch();
        batch.put(&k35, []);
        batch.commit();
    }
    let err35 = fnn::simulation::verify_all_store_invariants(&store)
        .expect_err("dangling prefix 35 must be rejected");
    assert!(
        err35.contains("INVOICE_PREIMAGE_PREFIX (35)"),
        "unexpected error: {err35}"
    );
}

#[test]
fn error_oracle_corrupt_mask_scopes_sqlite_corrupt_strictly() {
    use crate::oracle::{with_error_oracle, CoverageTracker};
    use crate::sqlite_vfs::DiskFault;

    // 1. SQLITE_CORRUPT panic is allowed ONLY when SilentBitrot/PhantomWrite/MisdirectPage fired.
    let cov = CoverageTracker::default();
    let res_allowed = with_error_oracle(|oracle| {
        tracing::error!("Actor unexpectedly panicked: database disk image is malformed");
        oracle.check(DiskFault::SilentBitrot.bit(), &cov)
    });
    assert!(res_allowed.is_ok());

    let res_rejected_no_mask = with_error_oracle(|oracle| {
        tracing::error!("Actor unexpectedly panicked: database disk image is malformed");
        oracle.check(DiskFault::WriteIo.bit(), &cov)
    });
    assert!(res_rejected_no_mask.is_err());

    // 2. Non-SQLite actor panic mentioning bare "malformed" (e.g. onion) must NEVER be masked
    //    even when SilentBitrot fired earlier in the run.
    let res_non_sqlite = with_error_oracle(|oracle| {
        tracing::error!("Actor unexpectedly panicked: malformed onion payload");
        oracle.check(DiskFault::SilentBitrot.bit(), &cov)
    });
    assert!(res_non_sqlite.is_err());
}
