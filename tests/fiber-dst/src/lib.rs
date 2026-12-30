//! Deterministic simulation testing for the Fiber Network.

#![cfg(not(target_arch = "wasm32"))]

mod chain;
mod chain_fault;
mod clock;
pub mod fuzz;
mod harness;
mod host;
mod lsp;
mod lsp_runtime;
mod oracle;
mod prng;
mod scenario;
mod shrink;
mod sqlite_vfs;
mod tower;
mod tx_mutator;
mod watchtower_chain;

pub use host::TraceMode;
pub use oracle::canary::{run_canary_suite, CanaryOutcome, CanaryReport, CanarySuite};
pub use oracle::{
    FaultTelemetry, InvariantEngine, InvariantFamily, InvariantViolation, MarkGuard, RunOutput,
    RunReport, TickInvariantReport,
};
pub use scenario::coverage::run_coverage_fixture;
pub use scenario::spec::{find_scenario_spec, ScenarioSpec, SCENARIO_SPECS};
pub use scenario::{
    run, run_with_report, with_fault_profile_override, with_probe_budget, with_trace_mode,
    FaultProfile, HardeningProbe, ProbeBudget, ProbeBudgetScheduler, RandomFaultPolicy, Scenario,
    TAIL_PROBE_SCHEDULED_PREFIX,
};
pub use shrink::{
    format_corpus_entry, load_corpus, parse_corpus, parse_fixture_scenario, parse_seed_or_sha,
    shrink_random_seed, shrink_random_seed_ddmin, shrink_sequence_ddmin,
    shrink_sequence_ddmin_parallel, with_schedule_filter, CorpusEntry, DdminResult,
    DdminShrinkResult, DerivedRandomConfig, FailureFingerprint, ScheduleFilter, ShrinkResult,
};
