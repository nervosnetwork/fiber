//! Deterministic simulation testing for the Fiber Network.

#![cfg(not(target_arch = "wasm32"))]

mod chain;
mod chain_fault;
mod harness;
mod host;
mod lsp;
mod lsp_runtime;
mod oracle;
mod scenario;
mod shrink;
mod sqlite_vfs;
mod tower;
mod watchtower_chain;

pub use oracle::{FaultTelemetry, RunOutput, RunReport};
pub use scenario::coverage::run_coverage_fixture;
pub use scenario::{run, run_with_report, HardeningProbe, RandomFaultPolicy, Scenario};
pub use shrink::{
    load_corpus, parse_corpus, parse_fixture_scenario, shrink_random_seed, shrink_sequence_ddmin,
    CorpusEntry, DdminResult, ShrinkResult,
};
