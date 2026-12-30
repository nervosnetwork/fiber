//! Deterministic subsystem fuzzer framework (`FuzzRunner` + `Exhaustigen`).
//!
//! Provides a uniform interface (`DeterministicFuzzer`) for high-throughput, seed-reproducible
//! subsystem fuzzers, 3x bit-for-bit determinism verification, standardized blake2b-256 state
//! digesting, and smoke-suite execution.

pub mod exhaustigen;
pub mod gossip_policy;
pub mod multi_channel_sync;
pub mod payment_mpp_router;
pub mod watchtower_settlement;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::time::Instant;

use anyhow::{bail, Context};

pub use exhaustigen::{Exhaustigen, MAX_CHOICE_DEPTH};

/// Computes a domain-separated blake2b-256 hex digest for fuzzer final state or step traces.
pub fn hash_fuzz_state(domain: &str, bytes: &[u8]) -> String {
    let mut hasher = ckb_hash::new_blake2b();
    hasher.update(b"fiber-dst-fuzz-state-v1:");
    hasher.update(&(domain.len() as u64).to_le_bytes());
    hasher.update(domain.as_bytes());
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
    let mut out = [0u8; 32];
    hasher.finalize(&mut out);
    hex::encode(out)
}

/// Deterministic execution summary returned by every [`DeterministicFuzzer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzReport {
    /// Registered name of the fuzzer.
    pub fuzzer: &'static str,
    /// Deterministic seed used for this run.
    pub seed: u64,
    /// Number of logical fuzzing steps executed.
    pub steps: usize,
    /// Domain-separated blake2b-256 hex digest of final state / step trace.
    pub state_digest: String,
    /// Count of invariant assertions checked during the run.
    pub invariants_checked: u64,
    /// Deterministic per-fuzzer counters (must be identical across repeated runs of the same seed).
    pub metrics: BTreeMap<String, u64>,
}

/// Contract implemented by every deterministic subsystem fuzzer in `fiber-dst`.
pub trait DeterministicFuzzer: Send + Sync {
    /// Unique CLI name (e.g. `"multichannel"`, `"graph"`, `"onion"`).
    fn name(&self) -> &'static str;

    /// One-line human-readable description shown by `fiber-dst fuzz list`.
    fn description(&self) -> &'static str;

    /// Default step budget used by `fiber-dst fuzz smoke` and when `--steps` is omitted.
    fn default_smoke_steps(&self) -> usize;

    /// Executes the fuzzer deterministically for `(seed, steps)` and returns its [`FuzzReport`].
    fn run(&self, seed: u64, steps: usize) -> anyhow::Result<FuzzReport>;
}

/// Registry and execution driver for [`DeterministicFuzzer`] implementations.
pub struct FuzzRunner;

impl FuzzRunner {
    /// Returns all registered production fuzzers.
    pub fn registered_fuzzers() -> Vec<Box<dyn DeterministicFuzzer>> {
        vec![
            Box::new(multi_channel_sync::MultiChannelSyncFuzzer),
            Box::new(watchtower_settlement::WatchtowerSettlementFuzzer),
            Box::new(payment_mpp_router::PaymentMppRouterFuzzer),
            Box::new(gossip_policy::GossipPolicyFuzzer),
        ]
    }

    /// Looks up a registered fuzzer by its exact [`DeterministicFuzzer::name`].
    pub fn find_fuzzer(name: &str) -> Option<Box<dyn DeterministicFuzzer>> {
        Self::registered_fuzzers()
            .into_iter()
            .find(|fuzzer| fuzzer.name() == name)
    }

    /// Executes a single fuzzer run for `(seed, steps)` and propagates any invariant error.
    pub fn run_one(
        fuzzer: &dyn DeterministicFuzzer,
        seed: u64,
        steps: usize,
    ) -> anyhow::Result<FuzzReport> {
        fuzzer.run(seed, steps).with_context(|| {
            format!(
                "fuzzer '{}' failed (seed={seed}, steps={steps})",
                fuzzer.name()
            )
        })
    }

    /// Executes `fuzzer` 3 times with identical `(seed, steps)` and fails if `state_digest`,
    /// `invariants_checked`, or `metrics` differ across any run.
    pub fn verify_determinism_3x(
        fuzzer: &dyn DeterministicFuzzer,
        seed: u64,
        steps: usize,
    ) -> anyhow::Result<FuzzReport> {
        let baseline = Self::run_one(fuzzer, seed, steps)
            .with_context(|| format!("determinism run 1/3 failed for '{}'", fuzzer.name()))?;

        for run_idx in 2..=3 {
            let current = Self::run_one(fuzzer, seed, steps).with_context(|| {
                format!("determinism run {run_idx}/3 failed for '{}'", fuzzer.name())
            })?;

            if current.state_digest != baseline.state_digest
                || current.invariants_checked != baseline.invariants_checked
                || current.metrics != baseline.metrics
            {
                bail!(
                    "determinism violation in fuzzer '{}' (seed={seed}, steps={steps}) on run {run_idx}/3:\n  \
                     baseline: state_digest={} invariants_checked={} metrics={:?}\n  \
                     run {run_idx}/3:  state_digest={} invariants_checked={} metrics={:?}",
                    fuzzer.name(),
                    baseline.state_digest,
                    baseline.invariants_checked,
                    baseline.metrics,
                    current.state_digest,
                    current.invariants_checked,
                    current.metrics,
                );
            }
        }

        Ok(baseline)
    }

    /// Runs all registered fuzzers at their [`DeterministicFuzzer::default_smoke_steps`], prints a
    /// tabular summary with throughput and elapsed time, and fails if any fuzzer fails.
    pub fn run_smoke(seed: u64) -> anyhow::Result<Vec<FuzzReport>> {
        let fuzzers = Self::registered_fuzzers();
        Self::run_smoke_with(&fuzzers, seed)
    }

    /// Runs the given slice of fuzzers at their [`DeterministicFuzzer::default_smoke_steps`],
    /// printing a tabular summary with throughput (`steps/s`) and elapsed time.
    pub fn run_smoke_with(
        fuzzers: &[Box<dyn DeterministicFuzzer>],
        seed: u64,
    ) -> anyhow::Result<Vec<FuzzReport>> {
        let mut reports = Vec::with_capacity(fuzzers.len());
        let suite_start = Instant::now();

        println!(
            "{:<24} {:>10} {:>10} {:>14} {:>12}  DIGEST",
            "FUZZER", "STEPS", "ELAPSED_MS", "STEPS/S", "INVARIANTS"
        );

        for fuzzer in fuzzers {
            let steps = fuzzer.default_smoke_steps();
            let start = Instant::now();
            let report = Self::run_one(fuzzer.as_ref(), seed, steps)?;
            let elapsed = start.elapsed();
            let elapsed_ms = elapsed.as_millis();
            let throughput = steps_per_sec(report.steps, elapsed.as_secs_f64());
            let digest_short = if report.state_digest.len() >= 16 {
                &report.state_digest[..16]
            } else {
                &report.state_digest
            };

            println!(
                "{:<24} {:>10} {:>10} {:>14.1} {:>12}  {}",
                report.fuzzer,
                report.steps,
                elapsed_ms,
                throughput,
                report.invariants_checked,
                digest_short
            );
            reports.push(report);
        }

        let total_steps: usize = reports.iter().map(|r| r.steps).sum();
        let total_elapsed = suite_start.elapsed();
        println!(
            "SMOKE summary: fuzzers={} seed={} total_steps={} elapsed_ms={} throughput={:.1} steps/s",
            reports.len(),
            seed,
            total_steps,
            total_elapsed.as_millis(),
            steps_per_sec(total_steps, total_elapsed.as_secs_f64()),
        );

        Ok(reports)
    }
}

/// Computes `steps / elapsed_secs` without producing `inf` or `NaN` for sub-nanosecond runs.
pub fn steps_per_sec(steps: usize, elapsed_secs: f64) -> f64 {
    if steps == 0 {
        return 0.0;
    }
    let denom = elapsed_secs.max(1e-9);
    (steps as f64) / denom
}
