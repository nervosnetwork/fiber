use std::collections::BTreeSet;

use super::{ProbeBudget, ProbeBudgetScheduler, TailProbeId};

#[test]
fn full_budget_runs_all_eligible_probes_in_canonical_order() {
    let diamond = ProbeBudgetScheduler::new(300_001, ProbeBudget::Full, true).unwrap();
    assert_eq!(diamond.selected(), TailProbeId::ALL);
    assert_eq!(diamond.budget(), ProbeBudget::Full);

    let non_diamond = ProbeBudgetScheduler::new(300_001, ProbeBudget::Full, false).unwrap();
    let expected: Vec<TailProbeId> = TailProbeId::ALL
        .iter()
        .copied()
        .filter(|p| !p.requires_diamond_core())
        .collect();
    assert_eq!(non_diamond.selected(), expected.as_slice());
    assert!(non_diamond.selected().len() < diamond.selected().len());
}

#[test]
fn fast_budget_is_100_percent_deterministic_and_preserves_canonical_order() {
    for seed in [1u64, 42, 300_001, 999_999, u64::MAX - 7] {
        let a = ProbeBudgetScheduler::new(seed, ProbeBudget::fast_default(), true).unwrap();
        let b = ProbeBudgetScheduler::new(seed, ProbeBudget::fast_default(), true).unwrap();
        assert_eq!(a.selected(), b.selected());
        assert_eq!(a.selected().len(), ProbeBudget::DEFAULT_FAST_SAMPLE_COUNT);
        // Must have no duplicates and preserve canonical registry order.
        let unique: BTreeSet<TailProbeId> = a.selected().iter().copied().collect();
        assert_eq!(unique.len(), a.selected().len());
        assert!(a.selected().windows(2).all(|w| w[0] < w[1]));

        // Non-diamond topologies must still receive a full `sample_count` of eligible probes.
        let nd = ProbeBudgetScheduler::new(seed, ProbeBudget::fast_default(), false).unwrap();
        assert_eq!(nd.selected().len(), ProbeBudget::DEFAULT_FAST_SAMPLE_COUNT);
        assert!(nd.selected().iter().all(|p| !p.requires_diamond_core()));
        assert!(nd.selected().windows(2).all(|w| w[0] < w[1]));
    }
}

#[test]
fn fast_budget_covers_entire_registry_across_50_consecutive_seeds() {
    let mut seen_all = BTreeSet::new();
    for seed in 300_001..=300_050 {
        let sched = ProbeBudgetScheduler::new(seed, ProbeBudget::fast_default(), true).unwrap();
        assert_eq!(
            sched.selected().len(),
            ProbeBudget::DEFAULT_FAST_SAMPLE_COUNT
        );
        for &probe in sched.selected() {
            seen_all.insert(probe);
        }
    }
    let expected: BTreeSet<TailProbeId> = TailProbeId::ALL.iter().copied().collect();
    let missing: Vec<TailProbeId> = expected.difference(&seen_all).copied().collect();
    assert!(
        missing.is_empty(),
        "Fast budget over 50 consecutive seeds missed tail probes: {missing:?}"
    );
}

#[test]
fn probe_registry_names_are_unique_and_coverage_keys_exist_in_oracle_registry() {
    let mut names = BTreeSet::new();
    let oracle_keys: BTreeSet<&'static str> = crate::oracle::SWARM_COVERAGE_PROBES
        .iter()
        .copied()
        .collect();
    for &probe in TailProbeId::ALL {
        assert!(
            names.insert(probe.name()),
            "duplicate tail probe name: {}",
            probe.name()
        );
        for &key in probe.coverage_keys() {
            assert!(
                oracle_keys.contains(key),
                "tail probe {} references unknown SWARM_COVERAGE_PROBES key '{key}'",
                probe.name()
            );
        }
    }
}

#[test]
fn sabotage_zero_sample_count_and_invalid_cli_budget_are_rejected() {
    assert!(
        ProbeBudgetScheduler::new(42, ProbeBudget::Fast { sample_count: 0 }, true).is_err(),
        "Fast {{ sample_count: 0 }} must be rejected"
    );
    assert!(ProbeBudget::parse("fast:0").is_err());
    assert!(ProbeBudget::parse("turbo").is_err());
    assert!(ProbeBudget::parse("").is_err());
    assert_eq!(ProbeBudget::parse("full").unwrap(), ProbeBudget::Full);
    assert_eq!(
        ProbeBudget::parse("fast").unwrap(),
        ProbeBudget::fast_default()
    );
    assert_eq!(
        ProbeBudget::parse("fast:7").unwrap(),
        ProbeBudget::Fast { sample_count: 7 }
    );
}

#[test]
fn unscheduled_coverage_keys_detects_missing_probe_and_clears_when_all_scheduled() {
    // Sabotage / negative check: if `CoopCloseReorg` was never scheduled, its coverage key
    // is reported as unscheduled; once scheduled, its key is no longer excluded so a real
    // 0-hit regression in `CoopCloseReorg` will be caught by sweep `--assert-coverage`.
    let mut scheduled = BTreeSet::new();
    let unscheduled_empty = ProbeBudgetScheduler::unscheduled_coverage_keys(&scheduled);
    assert!(unscheduled_empty.contains("chaos_coop_close_reorg"));
    assert!(unscheduled_empty.contains("swarm_storage_corruption_fail_closed"));

    scheduled.insert(TailProbeId::CoopCloseReorg.name().to_owned());
    let unscheduled_partial = ProbeBudgetScheduler::unscheduled_coverage_keys(&scheduled);
    assert!(
        !unscheduled_partial.contains("chaos_coop_close_reorg"),
        "scheduled probe's coverage key must NOT be excluded from coverage gate"
    );
    assert!(unscheduled_partial.contains("swarm_storage_corruption_fail_closed"));

    for &probe in TailProbeId::ALL {
        scheduled.insert(probe.name().to_owned());
    }
    assert!(
        ProbeBudgetScheduler::unscheduled_coverage_keys(&scheduled).is_empty(),
        "when all tail probes are scheduled, zero coverage keys may be excluded"
    );
}
