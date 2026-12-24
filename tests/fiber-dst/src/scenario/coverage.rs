use anyhow::{Context, Result};

use super::{Driver, CLOCK_OFFSET_MS, DRIVER_ELAPSED_MS, NODE_CLOCK_SKEW_MS, RUNTIME_NODE_MAP};
use crate::harness::{Harness, HarnessOptions};
use crate::host::Trace;
use crate::oracle::{
    compute_state_digest, digest_lines, CoverageTracker, LivenessOracle, RunOutput, RunReport,
    StorageIntegrityOracle,
};
use crate::tower::TowerMode;

struct ResetClock;

impl Drop for ResetClock {
    fn drop(&mut self) {
        CLOCK_OFFSET_MS.set(0);
        DRIVER_ELAPSED_MS.set(0);
        RUNTIME_NODE_MAP.with_borrow_mut(|nodes| nodes.clear());
        NODE_CLOCK_SKEW_MS.with_borrow_mut(|skew| skew.clear());
    }
}

/// Run a production coverage fixture, returning `None` for other fixture names.
pub fn run_coverage_fixture(name: &str, seed: u64) -> Result<Option<RunOutput>> {
    if name == "real-funding-reservations" {
        let (trace, state_digest) = super::real_funding::funding_reservations(seed)?;
        return Ok(Some(RunOutput {
            report: RunReport {
                scenario: name.to_owned(),
                seed,
                trace_digest: digest_lines(&trace),
                state_digest,
                faults: Default::default(),
                coverage: Default::default(),
                never_gates: Default::default(),
            },
            trace,
        }));
    }
    let (links, tower_mode, exercise): (_, _, fn(&mut Driver) -> Result<()>) = match name {
        "circular-rebalance" => (
            &[(0, 1), (1, 2), (2, 0)][..],
            None,
            Driver::circular_rebalance,
        ),
        "private-hinted-route" => (&[(0, 1), (1, 2)][..], None, Driver::private_hinted_route),
        "watchtower-reorg-restart" => (
            &[(0, 1)][..],
            Some(TowerMode::External),
            Driver::onchain_watchtower_reorg_restart,
        ),
        "shared-watchtower-contention" => (
            &[(0, 2), (1, 3)][..],
            Some(TowerMode::External),
            Driver::shared_watchtower_contention,
        ),
        "gossip-partition-reroute" => (
            &[(0, 1), (1, 3), (0, 2), (2, 3)][..],
            None,
            Driver::gossip_partition_reroute,
        ),
        _ => return Ok(None),
    };
    let trace = Trace::default();
    let coverage = CoverageTracker::default();
    coverage.register_default_never_gates();

    let result = crate::oracle::with_error_oracle(|oracle| {
        let state = fnn::simulation::run(seed ^ 0x0066_6962_6572, super::virtual_time, || {
            let _clock = ResetClock;
            let dir = tempfile::tempdir()?;
            let runtime = Harness::new_with_shared_watchtower(
                seed,
                dir.path(),
                trace.clone(),
                links,
                HarnessOptions {
                    duration: std::time::Duration::from_secs(180),
                    tcp_capacity: None,
                    tower_mode,
                    funding_timeout_seconds: None,
                    store_channel_cache_capacity: None,
                    disk_backed_storage: false,
                    diversify_node_config: false,
                    lsp: None,
                },
                (name == "shared-watchtower-contention").then_some(0),
            )?;
            oracle.register_secrets(&runtime.secrets);
            let mut driver = Driver {
                runtime,
                chaos: None,
                coverage: coverage.clone(),
            };
            driver
                .runtime
                .note(format_args!("seed={seed} fixture={name}"));
            exercise(&mut driver)?;
            driver.drain_external_watchtowers()?;
            LivenessOracle::audit_universal(&driver.runtime)?;
            StorageIntegrityOracle::audit(&driver.runtime)?;
            oracle.audit_secret_hygiene(&driver.runtime, &trace.borrow(), &coverage)?;
            Ok::<_, anyhow::Error>(compute_state_digest(&driver.runtime))
        })?;
        oracle.check(false, &coverage)?;
        Ok::<_, anyhow::Error>(state)
    });
    let state_digest = result.with_context(|| {
        let events = trace.borrow();
        format!("{name} seed {seed}\n{}", events.join("\n"))
    })?;
    let trace = trace.take();
    Ok(Some(RunOutput {
        report: RunReport {
            scenario: name.to_owned(),
            seed,
            trace_digest: digest_lines(&trace),
            state_digest,
            faults: coverage.fault_entries(),
            coverage: coverage.snapshot_hits(),
            never_gates: coverage.snapshot_never_gates(),
        },
        trace,
    }))
}
