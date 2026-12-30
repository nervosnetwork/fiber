use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::bail;

use super::{
    hash_fuzz_state, DeterministicFuzzer, Exhaustigen, FuzzReport, FuzzRunner, MAX_CHOICE_DEPTH,
};

#[test]
fn exhaustigen_cartesian_product_exact_without_duplicates() {
    let mut g = Exhaustigen::new();
    let mut seen = BTreeSet::new();
    let mut order = Vec::new();

    while !g.done() {
        let a = g.gen_bool();
        let b = g.gen_int(2);
        let c = g.gen_int_range(10, 12);
        let idx = g.gen_index(2);
        let tuple = (a, b, c, idx);
        assert!(
            seen.insert(tuple),
            "duplicate combination visited: {tuple:?}"
        );
        order.push(tuple);
    }

    // 2 * 3 * 3 * 2 = 36 combinations.
    assert_eq!(seen.len(), 36);
    assert_eq!(order.len(), 36);
    assert_eq!(g.iterations(), 36);
    // Calling done() again stays true without incrementing iterations.
    assert!(g.done());
    assert_eq!(g.iterations(), 36);
}

#[test]
fn exhaustigen_nested_dependent_choices() {
    let mut g = Exhaustigen::new();
    let mut visited = Vec::new();

    while !g.done() {
        let mode = g.gen_int(2);
        let sub = match mode {
            0 => vec![],
            1 => vec![g.gen_bool() as u32],
            2 => {
                let x = g.gen_int(1);
                let y = if x == 0 { g.gen_int(2) } else { g.gen_int(0) };
                vec![x, y]
            }
            _ => unreachable!(),
        };
        visited.push((mode, sub));
    }

    let expected = vec![
        (0, vec![]),
        (1, vec![0]),
        (1, vec![1]),
        (2, vec![0, 0]),
        (2, vec![0, 1]),
        (2, vec![0, 2]),
        (2, vec![1, 0]),
    ];
    assert_eq!(visited, expected);
    assert_eq!(g.iterations(), expected.len() as u64);
}

#[test]
fn exhaustigen_zero_choices_runs_once() {
    let mut g = Exhaustigen::new();
    let mut count = 0;
    while !g.done() {
        count += 1;
    }
    assert_eq!(count, 1);
    assert_eq!(g.iterations(), 1);
}

#[test]
#[should_panic(expected = "len > 0")]
fn exhaustigen_gen_index_empty_panics() {
    let mut g = Exhaustigen::new();
    assert!(!g.done());
    let _ = g.gen_index(0);
}

#[test]
#[should_panic(expected = "maximum choice depth")]
fn exhaustigen_enforces_max_depth() {
    let mut g = Exhaustigen::new();
    assert!(!g.done());
    for _ in 0..=MAX_CHOICE_DEPTH {
        let _ = g.gen_int(0);
    }
}

struct DeterministicSelfCheckFuzzer;

impl DeterministicFuzzer for DeterministicSelfCheckFuzzer {
    fn name(&self) -> &'static str {
        "self_check"
    }

    fn description(&self) -> &'static str {
        "Minimal deterministic fuzzer for unit tests"
    }

    fn default_smoke_steps(&self) -> usize {
        32
    }

    fn run(&self, seed: u64, steps: usize) -> anyhow::Result<FuzzReport> {
        let mut acc = seed ^ 0x9E37_79B9_7F4A_7C15;
        let mut invariants = 0u64;
        for step in 0..steps {
            acc = acc
                .wrapping_mul(6364136223846793005)
                .wrapping_add(step as u64 + 1);
            invariants += 1;
        }
        let mut metrics = BTreeMap::new();
        metrics.insert("acc_low".to_owned(), acc & 0xFFFF);
        metrics.insert("steps".to_owned(), steps as u64);
        Ok(FuzzReport {
            fuzzer: self.name(),
            seed,
            steps,
            state_digest: hash_fuzz_state(self.name(), &acc.to_le_bytes()),
            invariants_checked: invariants,
            metrics,
        })
    }
}

struct NondeterministicDigestFuzzer {
    counter: AtomicU64,
}

impl DeterministicFuzzer for NondeterministicDigestFuzzer {
    fn name(&self) -> &'static str {
        "sabotaged_digest"
    }

    fn description(&self) -> &'static str {
        "Sabotaged fuzzer that mutates state_digest across runs"
    }

    fn default_smoke_steps(&self) -> usize {
        8
    }

    fn run(&self, seed: u64, steps: usize) -> anyhow::Result<FuzzReport> {
        let nonce = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut payload = Vec::with_capacity(16);
        payload.extend_from_slice(&seed.to_le_bytes());
        payload.extend_from_slice(&nonce.to_le_bytes());
        Ok(FuzzReport {
            fuzzer: self.name(),
            seed,
            steps,
            state_digest: hash_fuzz_state(self.name(), &payload),
            invariants_checked: steps as u64,
            metrics: BTreeMap::new(),
        })
    }
}

struct NondeterministicMetricsFuzzer {
    counter: AtomicU64,
}

impl DeterministicFuzzer for NondeterministicMetricsFuzzer {
    fn name(&self) -> &'static str {
        "sabotaged_metrics"
    }

    fn description(&self) -> &'static str {
        "Sabotaged fuzzer that mutates metrics across runs"
    }

    fn default_smoke_steps(&self) -> usize {
        8
    }

    fn run(&self, seed: u64, steps: usize) -> anyhow::Result<FuzzReport> {
        let nonce = self.counter.fetch_add(1, Ordering::Relaxed);
        let mut metrics = BTreeMap::new();
        metrics.insert("drifting".to_owned(), nonce);
        Ok(FuzzReport {
            fuzzer: self.name(),
            seed,
            steps,
            state_digest: hash_fuzz_state(self.name(), &seed.to_le_bytes()),
            invariants_checked: steps as u64,
            metrics,
        })
    }
}

struct FailingInvariantFuzzer;

impl DeterministicFuzzer for FailingInvariantFuzzer {
    fn name(&self) -> &'static str {
        "failing_invariant"
    }

    fn description(&self) -> &'static str {
        "Fuzzer that triggers an invariant violation"
    }

    fn default_smoke_steps(&self) -> usize {
        4
    }

    fn run(&self, seed: u64, steps: usize) -> anyhow::Result<FuzzReport> {
        bail!("conservation invariant violated at seed={seed} steps={steps}")
    }
}

#[test]
fn verify_determinism_3x_passes_for_deterministic_fuzzer() {
    let fuzzer = DeterministicSelfCheckFuzzer;
    let report = FuzzRunner::verify_determinism_3x(&fuzzer, 42, 100).unwrap();
    assert_eq!(report.fuzzer, "self_check");
    assert_eq!(report.seed, 42);
    assert_eq!(report.steps, 100);
    assert_eq!(report.invariants_checked, 100);
    assert_eq!(report.state_digest.len(), 64);
}

#[test]
fn verify_determinism_3x_fails_on_nondeterministic_digest() {
    let fuzzer = NondeterministicDigestFuzzer {
        counter: AtomicU64::new(0),
    };
    let err = FuzzRunner::verify_determinism_3x(&fuzzer, 7, 16)
        .expect_err("nondeterministic digest must fail verify_determinism_3x");
    assert!(
        err.to_string().contains("determinism violation"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn verify_determinism_3x_fails_on_nondeterministic_metrics() {
    let fuzzer = NondeterministicMetricsFuzzer {
        counter: AtomicU64::new(0),
    };
    let err = FuzzRunner::verify_determinism_3x(&fuzzer, 7, 16)
        .expect_err("nondeterministic metrics must fail verify_determinism_3x");
    assert!(
        err.to_string().contains("determinism violation"),
        "unexpected error: {err:#}"
    );
}

#[test]
fn run_one_propagates_invariant_errors() {
    let fuzzer = FailingInvariantFuzzer;
    let err = FuzzRunner::run_one(&fuzzer, 99, 10)
        .expect_err("invariant error must propagate through run_one");
    let full = format!("{err:#}");
    assert!(
        full.contains("failing_invariant"),
        "missing fuzzer context: {full}"
    );
    assert!(
        full.contains("conservation invariant violated"),
        "missing root cause: {full}"
    );
}

#[test]
fn run_smoke_with_executes_all_fuzzers_and_fails_on_error() {
    let fuzzers: Vec<Box<dyn DeterministicFuzzer>> = vec![Box::new(DeterministicSelfCheckFuzzer)];
    let reports = FuzzRunner::run_smoke_with(&fuzzers, 123).unwrap();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0].steps, 32);

    let failing: Vec<Box<dyn DeterministicFuzzer>> = vec![
        Box::new(DeterministicSelfCheckFuzzer),
        Box::new(FailingInvariantFuzzer),
    ];
    let err =
        FuzzRunner::run_smoke_with(&failing, 123).expect_err("smoke must fail if any fuzzer fails");
    assert!(format!("{err:#}").contains("conservation invariant violated"));
}

#[test]
fn hash_fuzz_state_is_domain_separated_and_deterministic() {
    let a = hash_fuzz_state("ab", b"c");
    let b = hash_fuzz_state("a", b"bc");
    let a_again = hash_fuzz_state("ab", b"c");
    assert_eq!(a, a_again);
    assert_ne!(a, b);
    assert_eq!(a.len(), 64);
}
