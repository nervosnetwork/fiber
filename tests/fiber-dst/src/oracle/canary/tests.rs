use anyhow::bail;

use super::{evaluate_canary, CanaryReport, CanarySuite};

#[test]
fn canary_suite_passes_all_five_core_oracles() {
    let report = CanarySuite::run();
    assert_eq!(report.outcomes.len(), 5, "expected 5 core oracle canaries");
    assert!(
        report.all_passed(),
        "all 5 core oracle canaries must pass:\n{}",
        report.render_table()
    );

    let names: Vec<&str> = report.outcomes.iter().map(|o| o.oracle).collect();
    assert_eq!(
        names,
        vec![
            "ConsistencyOracle",
            "SecretHygieneOracle",
            "HotPathWorkBudgetOracle",
            "ResourceLifecycleOracle",
            "CrossModuleContractOracle",
        ]
    );

    let table = report.render_table();
    for name in names {
        assert!(
            table.contains("[PASS]") && table.contains(name),
            "summary table missing PASS entry for {name}:\n{table}"
        );
    }
}

#[test]
fn canary_suite_is_strictly_deterministic() {
    let first = CanarySuite::run();
    let second = CanarySuite::run();
    assert_eq!(
        first, second,
        "CanarySuite must produce identical results across repeated runs"
    );
    assert_eq!(first.render_table(), second.render_table());
}

#[test]
fn evaluate_canary_rejects_hollow_oracle_and_false_positive() {
    // 1. Hollow oracle (sabotage returns Ok) must fail.
    let hollow = evaluate_canary(
        "HollowOracle",
        Ok(()),
        &[(Ok(()), "expected violation")],
        "ok",
    );
    assert!(hollow.positive_passed);
    assert!(!hollow.sabotage_caught);
    assert!(!hollow.passed());
    assert!(hollow.detail.contains("NOT caught"));

    // 2. False positive (positive control returns Err) must fail.
    let false_pos = evaluate_canary(
        "NoisyOracle",
        Err(anyhow::anyhow!("spurious failure")),
        &[(
            Err(anyhow::anyhow!("expected violation")),
            "expected violation",
        )],
        "ok",
    );
    assert!(!false_pos.positive_passed);
    assert!(false_pos.sabotage_caught);
    assert!(!false_pos.passed());
    assert!(false_pos.detail.contains("positive false-positive"));

    // 3. Sabotage failing with wrong error category must fail.
    let wrong_err = evaluate_canary(
        "WrongErrorOracle",
        Ok(()),
        &[(
            Err(anyhow::anyhow!("unrelated io error")),
            "expected violation",
        )],
        "ok",
    );
    assert!(wrong_err.positive_passed);
    assert!(!wrong_err.sabotage_caught);
    assert!(!wrong_err.passed());
    assert!(wrong_err.detail.contains("wrong error"));

    let report = CanaryReport {
        outcomes: vec![hollow, false_pos, wrong_err],
    };
    assert!(!report.all_passed());
    let table = report.render_table();
    assert!(table.contains("[FAIL]"));
    assert!(table.contains("0/3 oracle canaries passed"));
}

#[test]
fn evaluate_canary_rejects_empty_sabotage_list() {
    let outcome = evaluate_canary("EmptySabotageOracle", Ok(()), &[], "ok");
    assert!(
        !outcome.passed(),
        "canary with zero sabotage checks must never pass"
    );

    let mut bad = CanaryReport {
        outcomes: vec![outcome],
    };
    assert!(!bad.all_passed());
    bad.outcomes.clear();
    assert!(!bad.all_passed(), "empty report must never pass");
}

#[test]
fn evaluate_canary_accepts_clean_positive_and_matching_sabotage() {
    let outcome = evaluate_canary(
        "HealthyOracle",
        Ok(()),
        &[(
            (|| -> anyhow::Result<()> { bail!("detected expected violation") })(),
            "expected violation",
        )],
        "all good",
    );
    assert!(outcome.passed());
    assert_eq!(outcome.detail, "all good");
}
