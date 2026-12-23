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

    // Registered text matching is case sensitive. The token index for post-run audits uses bytes.
    assert_eq!(logs.scan(&secret.to_ascii_uppercase()), None);
    assert!(logs.logged_hex.contains(&bytes));
    assert_eq!(logs.scan(&secret), Some("registered"));
}
