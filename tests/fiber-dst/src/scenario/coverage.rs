use anyhow::{Context, Result};

use super::{Driver, CLOCK_OFFSET_MS, DRIVER_ELAPSED_MS, NODE_CLOCKS, RUNTIME_NODE_MAP};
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
        NODE_CLOCKS.with_borrow_mut(|clocks| clocks.clear());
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
    let trace = Trace::with_mode(super::current_trace_mode());
    let coverage = CoverageTracker::default();
    coverage.register_default_never_gates();
    let cluster_dump_cell = std::cell::RefCell::new(String::new());

    let result = crate::sqlite_vfs::with_ephemeral_mem_vfs(|| {
        crate::oracle::with_error_oracle(|oracle| {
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
                    min_message_latency: None,
                    max_message_latency: None,
                    tower_mode,
                    funding_timeout_seconds: None,
                    store_channel_cache_capacity: None,
                    disk_backed_storage: false,
                    diversify_node_config: false,
                    fiber_overrides: None,
                    lsp: None,
                },
                (name == "shared-watchtower-contention").then_some(0),
            )?;
            oracle.register_secrets(&runtime.secrets);
            trace.register_secrets(&runtime.secrets);
            let mut driver = Driver {
                runtime,
                chaos: None,
                coverage: coverage.clone(),
            };
            driver
                .runtime
                .note(format_args!("seed={seed} fixture={name}"));
            let inner = (|| -> Result<String> {
                exercise(&mut driver)?;
                driver.drain_external_watchtowers()?;
                LivenessOracle::audit_universal(&driver.runtime)?;
                StorageIntegrityOracle::audit(&driver.runtime)?;
                oracle.audit_secret_hygiene(&driver.runtime, &trace, &coverage)?;
                Ok(compute_state_digest(&driver.runtime))
            })();
            if inner.is_err() {
                *cluster_dump_cell.borrow_mut() = driver.runtime.dump_cluster_table();
            }
            inner
        })?;
        oracle.check(0, &coverage)?;
        Ok::<_, anyhow::Error>(state)
        })
    });
    let state_digest = result.with_context(|| {
        let dump = cluster_dump_cell.borrow();
        let tail = trace.tail_text(256);
        if dump.is_empty() {
            format!("{name} seed {seed}\n{tail}")
        } else {
            format!("{name} seed {seed}\n{dump}{tail}")
        }
    })?;
    let trace_digest = trace.finalize_digest();
    let trace_lines = trace.take_lines();
    Ok(Some(RunOutput {
        report: RunReport {
            scenario: name.to_owned(),
            seed,
            trace_digest,
            state_digest,
            faults: coverage.fault_entries(),
            coverage: coverage.snapshot_hits(),
            never_gates: coverage.snapshot_never_gates(),
        },
        trace: trace_lines,
    }))
}
