//! Standalone high-throughput deterministic component micro-fuzzers for Fiber Network Node.

pub mod channel_v2;
pub mod exhaustigen;
pub mod gossip_policy;
pub mod graph_router;
pub mod mem_vfs;
pub mod prng;
pub mod store_index;
pub mod watchtower_reconcile;

#[cfg(test)]
mod tests;

use anyhow::{bail, Result};

use crate::prng::SimPrng;

/// Deliberate planted-bug canary fuzzer that MUST fail quickly on every seed, proving that the
/// fuzzer harness and CLI fail closed instead of silently swallowing assertion violations.
pub fn run_canary_fuzz(seed: u64, steps: usize) -> Result<String> {
    let mut rng = SimPrng::from_seed(seed).fork("canary");
    let trigger = rng.range_usize(1, steps.clamp(2, 64));
    let mut acc: u64 = 0;
    for step in 0..steps.max(trigger + 1) {
        acc = acc.wrapping_add(rng.next_u64());
        if step == trigger {
            bail!(
                "CANARY_PLANTED_BUG_CAUGHT: intentional invariant violation at step={step} seed={seed} acc={acc:#x}"
            );
        }
    }
    unreachable!("canary must always fail")
}

/// Summary of one micro-fuzzer run.
#[derive(Clone, Debug)]
pub struct FuzzOutcome {
    pub target: &'static str,
    pub seed: u64,
    pub steps: usize,
    pub wall_ms: u64,
    pub digest: String,
}

type FuzzRunner = fn(u64, usize) -> Result<String>;

/// Run the fast deterministic CI smoke gate across all 5 real micro-fuzzers (target <15s total).
pub fn run_smoke_suite(seed: u64) -> Result<Vec<FuzzOutcome>> {
    use std::time::Instant;

    let plan: [(&'static str, usize, FuzzRunner); 5] = [
        ("channel_v2", 10_000, channel_v2::run_channel_v2_fuzz),
        (
            "gossip_policy",
            20_000,
            gossip_policy::run_gossip_policy_fuzz,
        ),
        ("graph_router", 3_000, graph_router::run_graph_router_fuzz),
        (
            "watchtower_reconcile",
            3_000,
            watchtower_reconcile::run_watchtower_reconcile_fuzz,
        ),
        ("store_index", 5_000, store_index::run_store_index_fuzz),
    ];

    let mut outcomes = Vec::with_capacity(plan.len());
    for (target, steps, runner) in plan {
        let t0 = Instant::now();
        let digest = runner(seed, steps)?;
        let wall_ms = t0.elapsed().as_millis() as u64;
        outcomes.push(FuzzOutcome {
            target,
            seed,
            steps,
            wall_ms,
            digest,
        });
    }
    Ok(outcomes)
}
